//! Provider-neutral AI usage admission: a hard monthly cost ledger plus bounded
//! per-session token accounting.
//!
//! Every model call reserves its worst-case charge *before* it starts. The
//! reservation and its pending settlement are persisted together before the
//! call. Only known, in-bound usage refunds the unused part.
//!
//! A persistent ledger is provisioned once, explicitly ([`Ledger::provision`]);
//! normal startup only opens an existing file and never invents spend history,
//! so a lost file or an empty volume cannot reset the month. One process holds an
//! exclusive lock for its lifetime, so independent writers cannot overwrite each
//! other's spend. Restart refuses a ledger with pending settlements, including
//! after a crash or a failed overage write. Do not roll over an unsettled month.
//!
//! [`Metered`] applies the ledger at the provider boundary, so intent routing,
//! assistant chat and any later route are admitted by the same code.
use nabs_identity::Scope;
use nabs_model_adapter::v1::{
    CallBudget, ModelDescriptor, ModelProvider, ModelRequest, ProviderError, ProviderResponse,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// The public demonstration environment may never exceed EUR 20 per month.
pub(super) const PUBLIC_DEMO_CEILING_MICRO_EUR: u64 = 20_000_000;
const MAX_SESSIONS: usize = 4096;
const SESSION_IDLE: Duration = Duration::from_secs(3600);
const LEDGER_FILE_LIMIT: u64 = 1024;

/// Price per million tokens in micro-EUR. Unknown prices are not representable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Cost {
    /// The operator asserts that calls have no marginal charge (local models).
    Free,
    Metered {
        input_micro_eur_per_million: u32,
        output_micro_eur_per_million: u32,
    },
}

impl Cost {
    /// Upper bound for a call, rounded up. `None` only on overflow.
    pub(super) fn charge(self, input_tokens: u32, output_tokens: u32) -> Option<u64> {
        match self {
            Self::Free => Some(0),
            Self::Metered {
                input_micro_eur_per_million: input,
                output_micro_eur_per_million: output,
            } => {
                let micro = u128::from(input_tokens) * u128::from(input)
                    + u128::from(output_tokens) * u128::from(output);
                u64::try_from(micro.div_ceil(1_000_000)).ok()
            }
        }
    }

    pub(super) fn is_metered(self) -> bool {
        matches!(self, Self::Metered { .. })
    }

    /// A metered price must be positive so a typo cannot make paid calls look free.
    pub(super) fn priced(self) -> bool {
        match self {
            Self::Free => true,
            Self::Metered {
                input_micro_eur_per_million: input,
                output_micro_eur_per_million: output,
            } => input > 0 && output > 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Denied {
    /// The monthly or session limit would be exceeded.
    Budget,
    /// The ledger cannot be read or persisted; metered calls fail closed.
    LedgerUnavailable,
    /// A persistent ledger was configured but its file does not exist. Normal
    /// startup never creates it; see [`Ledger::provision`].
    LedgerMissing,
    /// Another process (or ledger) holds the exclusive writer lock.
    LedgerLocked,
    /// Recorded spend is incomplete and requires reconciliation.
    LedgerUnsettled,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    month: String,
    reserved_micro_eur: u64,
    #[serde(default)]
    pending: u32,
}

struct Month {
    stored: Stored,
    // The disk total includes settled charges plus all worst-case reservations.
    // Only the running writer can split that total while calls are pending;
    // startup refuses a pending disk record rather than guessing the split.
    outstanding_micro_eur: u64,
    uncertain: bool,
}

pub(super) struct MonthlyBalance {
    pub(super) month: String,
    pub(super) spent: u64,
    pub(super) reserved: u64,
    pub(super) available: u64,
    pub(super) warning: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BalanceUnknown {
    NotPersistent,
    LedgerUncertain,
    MonthRolloverPending,
}

type DirectorySync = Box<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;

pub(super) struct Ledger {
    limit: u64,
    path: Option<PathBuf>,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
    sync_directory: DirectorySync,
    state: Mutex<Month>,
    /// Exclusive advisory lock on `<ledger>.lock`, held until the ledger is dropped.
    _writer: Option<File>,
}

/// Until settled, this call is recorded as pending in the ledger.
#[must_use]
struct Reservation(u64);

enum Settlement {
    Unreported,
    Measured(u64),
    OutsideBounds(Option<u64>),
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Calendar month in UTC, `YYYY-MM` (civil-from-days).
pub(super) fn month_label(unix_seconds: u64) -> String {
    let days = i64::try_from(unix_seconds / 86_400).unwrap_or(0) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}")
}

impl Ledger {
    pub(super) fn open(limit: u64, path: Option<&Path>) -> Result<Self, Denied> {
        Self::open_with_clock(limit, path, unix_now)
    }

    pub(super) fn open_with_clock(
        limit: u64,
        path: Option<&Path>,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, Denied> {
        let (stored, writer) = if let Some(path) = path {
            // Lock first so a concurrent writer cannot change the file while it is read.
            let writer = lock_writer(path)?;
            let stored = read_ledger(path)?;
            if stored.pending != 0 {
                return Err(Denied::LedgerUnsettled);
            }
            (stored, Some(writer))
        } else {
            (Stored::empty(month_label(clock())), None)
        };
        Ok(Self {
            limit,
            path: path.map(Path::to_path_buf),
            clock: Box::new(clock),
            sync_directory: Box::new(sync_directory),
            state: Mutex::new(Month {
                stored,
                outstanding_micro_eur: 0,
                uncertain: false,
            }),
            _writer: writer,
        })
    }

    /// Create the ledger file with zero spend for the current month. This is the
    /// only place a ledger is created and it refuses to touch an existing file, so
    /// it cannot reset recorded spend. Run it once per deployment, on the
    /// persistent volume, before the first paid start.
    pub(super) fn provision(path: &Path) -> io::Result<()> {
        Self::provision_with_clock(path, unix_now)
    }

    pub(super) fn provision_with_clock(path: &Path, clock: impl Fn() -> u64) -> io::Result<()> {
        let _writer = lock_writer(path).map_err(|_| io::Error::other("ledger is locked"))?;
        let bytes = serde_json::to_vec(&Stored::empty(month_label(clock())))?;
        let temporary = temporary_path(path);
        File::create(&temporary).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        })?;
        // A hard link fails if the ledger exists, unlike a rename.
        let linked = std::fs::hard_link(&temporary, path);
        let _ = std::fs::remove_file(&temporary);
        linked?;
        sync_directory(path)
    }

    /// Replace the directory sync, to prove that its failure is not ignored.
    #[cfg(test)]
    fn with_directory_sync(
        mut self,
        sync: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.sync_directory = Box::new(sync);
        self
    }

    pub(super) fn limit(&self) -> u64 {
        self.limit
    }

    pub(super) fn is_persistent(&self) -> bool {
        self.path.is_some()
    }

    /// Observe the same cap and UTC period as admission without advancing the
    /// persisted month or acquiring a second writer lock.
    pub(super) fn monthly_balance(&self) -> Result<MonthlyBalance, BalanceUnknown> {
        if !self.is_persistent() {
            return Err(BalanceUnknown::NotPersistent);
        }
        let month = self
            .state
            .lock()
            .map_err(|_| BalanceUnknown::LedgerUncertain)?;
        if month.uncertain {
            return Err(BalanceUnknown::LedgerUncertain);
        }
        let now = month_label((self.clock)());
        let (label, committed, reserved) = if month.rolls_over(&now) {
            if month.stored.pending != 0 {
                return Err(BalanceUnknown::MonthRolloverPending);
            }
            (now, 0, 0)
        } else {
            (
                month.stored.month.clone(),
                month.stored.reserved_micro_eur,
                month.outstanding_micro_eur,
            )
        };
        Ok(MonthlyBalance {
            month: label,
            spent: committed
                .checked_sub(reserved)
                .ok_or(BalanceUnknown::LedgerUncertain)?,
            reserved,
            available: self.limit.saturating_sub(committed),
            warning: u128::from(committed) * 5 >= u128::from(self.limit) * 4,
        })
    }

    /// Reserve `micro_eur` against the current UTC month. A paid reservation is
    /// admitted only after it is durable.
    fn reserve(&self, micro_eur: u64) -> Result<Reservation, Denied> {
        if micro_eur == 0 {
            return Ok(Reservation(0));
        }
        let mut month = self.state.lock().map_err(|_| Denied::LedgerUnavailable)?;
        if month.uncertain {
            return Err(Denied::LedgerUnavailable);
        }
        let label = month_label((self.clock)());
        // Never roll over while calls may still report a charge for the old month.
        let mut updated = if month.rolls_over(&label) {
            if month.stored.pending != 0 {
                return Err(Denied::Budget);
            }
            Stored::empty(label)
        } else {
            month.stored.clone()
        };
        updated.reserved_micro_eur = updated
            .reserved_micro_eur
            .checked_add(micro_eur)
            .filter(|total| *total <= self.limit)
            .ok_or(Denied::Budget)?;
        let outstanding = month
            .outstanding_micro_eur
            .checked_add(micro_eur)
            .ok_or(Denied::Budget)?;
        updated.pending = updated.pending.checked_add(1).ok_or(Denied::Budget)?;
        if self.persist(&updated).is_err() {
            month.uncertain = true;
            return Err(Denied::LedgerUnavailable);
        }
        month.stored = updated;
        month.outstanding_micro_eur = outstanding;
        Ok(Reservation(micro_eur))
    }

    fn settle(&self, reservation: Reservation, settlement: Settlement) -> Result<(), Denied> {
        let Reservation(worst) = reservation;
        if worst == 0 {
            return Ok(());
        }
        let mut month = self.state.lock().map_err(|_| Denied::LedgerUnavailable)?;
        if month.uncertain {
            // A later concurrent settlement must not clear an unresolved charge.
            return Err(Denied::LedgerUnavailable);
        }
        let (charge, outside_bounds) = match settlement {
            Settlement::Measured(actual) => (actual, actual > worst),
            Settlement::Unreported => (worst, false),
            Settlement::OutsideBounds(actual) => (actual.unwrap_or(worst).max(worst), true),
        };
        let mut updated = month.stored.clone();
        updated.reserved_micro_eur = updated
            .reserved_micro_eur
            .saturating_sub(worst)
            .saturating_add(charge);
        if !outside_bounds {
            updated.pending = updated
                .pending
                .checked_sub(1)
                .ok_or(Denied::LedgerUnavailable)?;
        }
        let outstanding = month
            .outstanding_micro_eur
            .checked_sub(worst)
            .ok_or(Denied::LedgerUnavailable)?;
        if self.persist(&updated).is_ok() {
            month.stored = updated;
            month.outstanding_micro_eur = outstanding;
            month.uncertain = outside_bounds;
            Ok(())
        } else {
            month.stored.reserved_micro_eur = month
                .stored
                .reserved_micro_eur
                .max(updated.reserved_micro_eur);
            month.uncertain = true;
            Err(Denied::LedgerUnavailable)
        }
    }

    pub(super) fn reserved(&self) -> u64 {
        self.state
            .lock()
            .map_or(self.limit, |month| month.stored.reserved_micro_eur)
    }

    fn persist(&self, stored: &Stored) -> io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        write_ledger(path, stored, &*self.sync_directory)
    }
}

impl Month {
    fn rolls_over(&self, label: &str) -> bool {
        label > self.stored.month.as_str()
    }
}

impl Stored {
    fn empty(month: String) -> Self {
        Self {
            month,
            reserved_micro_eur: 0,
            pending: 0,
        }
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut temporary = path.to_path_buf().into_os_string();
    temporary.push(".tmp");
    PathBuf::from(temporary)
}

fn lock_writer(path: &Path) -> Result<File, Denied> {
    let mut lock = path.to_path_buf().into_os_string();
    lock.push(".lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)
        .map_err(|_| Denied::LedgerUnavailable)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => Denied::LedgerLocked,
        std::fs::TryLockError::Error(_) => Denied::LedgerUnavailable,
    })?;
    Ok(file)
}

/// The directory entry is what makes the rename survive a crash, so a failed
/// sync is an error, not a best effort.
fn sync_directory(path: &Path) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(directory)?.sync_all()
}

/// Write through a synced temporary file and an atomic rename, so a crash leaves
/// either the previous or the new amount and never a partial file. Only the single
/// lock-holding writer calls this, so the fixed temporary name is not shared.
fn write_ledger(
    path: &Path,
    stored: &Stored,
    sync_directory: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(stored)?;
    let temporary = temporary_path(path);
    File::create(&temporary).and_then(|mut file| {
        file.write_all(&bytes)?;
        file.sync_all()
    })?;
    std::fs::rename(&temporary, path)?;
    sync_directory(path)
}

fn read_ledger(path: &Path) -> Result<Stored, Denied> {
    use std::io::Read;
    let file = File::open(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => Denied::LedgerMissing,
        _ => Denied::LedgerUnavailable,
    })?;
    let mut bytes = Vec::new();
    file.take(LEDGER_FILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Denied::LedgerUnavailable)?;
    if bytes.len() as u64 > LEDGER_FILE_LIMIT {
        return Err(Denied::LedgerUnavailable);
    }
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Denied::LedgerUnavailable);
    }
    let stored: Stored = serde_json::from_slice(&bytes).map_err(|_| Denied::LedgerUnavailable)?;
    let valid = stored.month.len() == 7
        && stored.month.bytes().enumerate().all(|(index, byte)| {
            if index == 4 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        });
    (valid && matches!(stored.month[5..].parse::<u8>(), Ok(1..=12)))
        .then_some(stored)
        .ok_or(Denied::LedgerUnavailable)
}

/// Wraps a provider so that every call, whatever the request kind, reserves its
/// worst-case price in the shared ledger before the provider is contacted.
/// There is no way to build an enabled route without it.
pub(super) struct Metered<P> {
    inner: P,
    ledger: Arc<Ledger>,
    cost: Cost,
}

impl<P> Metered<P> {
    pub(super) fn new(inner: P, ledger: Arc<Ledger>, cost: Cost) -> Self {
        Self {
            inner,
            ledger,
            cost,
        }
    }
}

/// Owns the pending entry across the provider future. On cancellation, record the
/// worst case off the async executor. A crash before that write stays fail-closed.
struct PendingCharge {
    ledger: Arc<Ledger>,
    reservation: Option<Reservation>,
    runtime: tokio::runtime::Handle,
}

impl PendingCharge {
    async fn reserve(ledger: Arc<Ledger>, worst: u64) -> Result<Self, Denied> {
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let reservation = ledger.reserve(worst)?;
            Ok(Self {
                ledger,
                reservation: Some(reservation),
                runtime,
            })
        })
        .await
        .map_err(|_| Denied::LedgerUnavailable)?
    }

    async fn settle(mut self, settlement: Settlement) -> Result<(), Denied> {
        tokio::task::spawn_blocking(move || {
            let reservation = self.reservation.take().ok_or(Denied::LedgerUnavailable)?;
            self.ledger.settle(reservation, settlement)
        })
        .await
        .map_err(|_| Denied::LedgerUnavailable)?
    }
}

impl Drop for PendingCharge {
    fn drop(&mut self) {
        if let Some(reservation) = self.reservation.take() {
            let ledger = self.ledger.clone();
            self.runtime.spawn_blocking(move || {
                let _ = ledger.settle(reservation, Settlement::Unreported);
            });
        }
    }
}

/// Chat template overhead of one call, in tokens.
const TEMPLATE_TOKENS: u64 = 64;
/// What the template adds to each message.
const MESSAGE_TOKENS: u64 = 8;

/// The most input tokens this request can use. Assistant chats are bounded by their own
/// size, since their configured context can be large; the fast route's fixed small budget
/// keeps reserving it whole.
fn input_bound(request: &ModelRequest<'_>, budget: CallBudget) -> u32 {
    let (bytes, messages) = match request {
        ModelRequest::Chat { system, user } => (system.len() + user.len(), 0),
        ModelRequest::Converse { messages } => (
            messages.iter().map(|message| message.content.len()).sum(),
            messages.len() as u64,
        ),
        _ => return budget.max_input_tokens,
    };
    let bound = u64::try_from(bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(TEMPLATE_TOKENS)
        .saturating_add(messages * MESSAGE_TOKENS);
    u32::try_from(bound).map_or(budget.max_input_tokens, |bound| {
        bound.min(budget.max_input_tokens)
    })
}

impl<P: ModelProvider + Sync> ModelProvider for Metered<P> {
    fn descriptor(&self) -> ModelDescriptor<'_> {
        self.inner.descriptor()
    }

    async fn invoke(
        &self,
        request: ModelRequest<'_>,
        budget: CallBudget,
    ) -> Result<ProviderResponse, ProviderError> {
        if !self.cost.is_metered() {
            return self.inner.invoke(request, budget).await;
        }
        // Reserve what this call can cost, not what the largest possible prompt could: a
        // token is at least one byte, so the request's bytes plus the chat template bound
        // its input tokens. The provider's reported usage settles the charge.
        let worst = self
            .cost
            .charge(input_bound(&request, budget), budget.max_output_tokens)
            .ok_or(ProviderError::BudgetExceeded)?;
        let pending = PendingCharge::reserve(self.ledger.clone(), worst)
            .await
            .map_err(|_| ProviderError::BudgetExceeded)?;
        let response = self.inner.invoke(request, budget).await;
        let charge = |used: nabs_model_adapter::v1::TokenUsage| {
            self.cost.charge(used.input_tokens, used.output_tokens)
        };
        let settlement = match &response {
            Err(ProviderError::UsageOutsideBounds(used)) => {
                Settlement::OutsideBounds(charge(*used))
            }
            Ok(response) => match response.usage {
                Some(used)
                    if used.input_tokens > budget.max_input_tokens
                        || used.output_tokens > budget.max_output_tokens =>
                {
                    Settlement::OutsideBounds(charge(used))
                }
                usage => usage
                    .and_then(charge)
                    .map_or(Settlement::Unreported, Settlement::Measured),
            },
            Err(_) => Settlement::Unreported,
        };
        let outside_bounds = matches!(settlement, Settlement::OutsideBounds(_));
        pending
            .settle(settlement)
            .await
            .map_err(|_| ProviderError::BudgetExceeded)?;
        if outside_bounds {
            return Err(ProviderError::BudgetExceeded);
        }
        response
    }
}

/// Token accounting per verified actor and client-chosen session ID. Sessions
/// are never evicted while active, so a limit cannot be reset by creating
/// sessions; a full table rejects new sessions instead.
pub(super) struct Sessions {
    limit: u64,
    /// By tenant, company, person and conversation: companies never share a conversation.
    table: Mutex<HashMap<[Uuid; 4], Entry>>,
}

struct Entry {
    tokens: u64,
    touched: std::time::Instant,
}

impl Sessions {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            table: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn reserve(&self, scope: Scope, session: Uuid, tokens: u64) -> Result<(), Denied> {
        let key = [scope.tenant, scope.organization, scope.actor, session];
        let mut table = self.table.lock().map_err(|_| Denied::Budget)?;
        let now = std::time::Instant::now();
        if table.len() >= MAX_SESSIONS {
            table.retain(|_, entry| now.duration_since(entry.touched) < SESSION_IDLE);
        }
        if table.len() >= MAX_SESSIONS && !table.contains_key(&key) {
            return Err(Denied::Budget);
        }
        let entry = table.entry(key).or_insert(Entry {
            tokens: 0,
            touched: now,
        });
        if now.duration_since(entry.touched) >= SESSION_IDLE {
            entry.tokens = 0;
        }
        let total = entry
            .tokens
            .checked_add(tokens)
            .filter(|total| *total <= self.limit)
            .ok_or(Denied::Budget)?;
        entry.tokens = total;
        entry.touched = now;
        Ok(())
    }

    pub(super) fn refund(&self, scope: Scope, session: Uuid, tokens: u64) {
        let key = [scope.tenant, scope.organization, scope.actor, session];
        if let Ok(mut table) = self.table.lock()
            && let Some(entry) = table.get_mut(&key)
        {
            entry.tokens = entry.tokens.saturating_sub(tokens);
        }
    }
}

#[cfg(test)]
mod tests;
