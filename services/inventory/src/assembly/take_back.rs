//! Taking back a completion that was reported by mistake. The finished pieces leave the stock, the
//! parts they used come back and are reserved for the same assembly order, and the pieces are
//! still to build. The completion stays as it was reported; the take-back stands next to it.
use super::*;

pub(super) const PATH: &str = "/v1/inventory/assembly-orders/{assembly_order_id}/take-backs";
const MAX_REASON: usize = 200;

/// What a completion was reported without, in steps of the component's unit.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Missing {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(super) line_id: Uuid,
    pub(super) steps: i32,
}

pub(super) fn none(pieces: &i32) -> bool {
    *pieces == 0
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TakeBack {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    completion_id: Uuid,
    quantity: i32,
    /// What the request named; empty when it took back all pieces that were left.
    requested_serial_numbers: Vec<String>,
    serial_numbers: Vec<String>,
    reason: String,
    #[serde(with = "uuid::serde::hyphenated")]
    actor_id: Uuid,
    taken_back_at: DateTime,
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct View {
    command_id: Uuid,
    completion_id: Uuid,
    quantity: Quantity,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    serial_numbers: Vec<String>,
    reason: String,
    taken_back_by: Uuid,
    taken_back_at: String,
}

impl TakeBack {
    pub(super) fn view(&self) -> Result<View> {
        let at = self.taken_back_at.try_to_rfc3339_string();
        Ok(View {
            command_id: self.command_id,
            completion_id: self.completion_id,
            quantity: pieces(self.quantity).ok_or_else(inconsistent)?,
            serial_numbers: self.serial_numbers.clone(),
            reason: self.reason.clone(),
            taken_back_by: self.actor_id,
            taken_back_at: at.map_err(|_| inconsistent())?,
        })
    }
}

impl Record {
    /// The serial numbers of a completion that nobody took back.
    pub(super) fn still_built<'a>(
        &'a self,
        done: &'a Completion,
    ) -> impl Iterator<Item = &'a String> {
        done.serial_numbers.iter().filter(|number| {
            !self.take_backs.iter().any(|back| {
                back.completion_id == done.command_id && back.serial_numbers.contains(number)
            })
        })
    }
}

/// Keeps which versions a component used, the latest last.
pub(super) fn note_used(component: &mut Component, picks: Vec<Pick>) {
    for pick in picks {
        match component.used.last_mut() {
            Some(last) if last.article_version == pick.article_version => {
                last.quantity += pick.quantity;
            }
            _ => component.used.push(pick),
        }
    }
}

/// The versions of `steps` returned parts, the latest used first. Parts used before the versions
/// were kept count as the version the bill of materials asks for.
fn returned(component: &mut Component, mut steps: i32) -> Vec<(Option<ArticleVersion>, i32)> {
    let mut back = Vec::new();
    while steps > 0
        && let Some(last) = component.used.last_mut()
    {
        let quantity = last.quantity.min(steps);
        back.push((Some(last.article_version.clone()), quantity));
        last.quantity -= quantity;
        steps -= quantity;
        if last.quantity == 0 {
            component.used.pop();
        }
    }
    if steps > 0 {
        back.push((component.article_version.clone(), steps));
    }
    back
}

#[derive(Debug)]
pub(super) struct Command {
    pub(super) command_id: Uuid,
    pub(super) completion_id: Uuid,
    pub(super) quantity: i32,
    pub(super) serial_numbers: Vec<String>,
    pub(super) reason: String,
}

fn conflict(code: &'static str, detail: impl Into<String>) -> Error {
    reject(Rejected::Conflict(code, detail.into()))
}

fn gone(gone: &building::Gone, what: &str) -> Error {
    match gone {
        building::Gone::Shipped => conflict(
            "already_shipped",
            format!("{what} is shipped already; once it is back, correct the stock instead"),
        ),
        building::Gone::Installed => conflict(
            "already_installed",
            format!("{what} is built into another assembly; take that one back first"),
        ),
    }
}

/// Refuses a number that is none of the ones left.
fn known(left: &[String], command: &Command) -> Result<()> {
    let Some(unknown) = (command.serial_numbers.iter()).find(|number| !left.contains(number))
    else {
        return Ok(());
    };
    let left = if left.is_empty() {
        "none".to_owned()
    } else {
        left.join(", ")
    };
    Err(reject(Rejected::Invalid(
        "serial_number_unknown",
        format!("{unknown} is none of the pieces left to take back: {left}"),
    )))
}

/// The numbers to take back: all that are left, or the ones named.
fn numbers(record: &Record, done: &Completion, command: &Command) -> Result<Vec<String>> {
    let left: Vec<String> = record.still_built(done).cloned().collect();
    if left.is_empty() && !command.serial_numbers.is_empty() {
        return Err(reject(Rejected::Invalid(
            "no_serial_numbers",
            "These pieces have no serial numbers".into(),
        )));
    }
    let wanted = usize::try_from(command.quantity).map_err(|_| inconsistent())?;
    if left.is_empty() || (command.serial_numbers.is_empty() && wanted == left.len()) {
        return Ok(left);
    }
    known(&left, command)?;
    let named: BTreeSet<_> = command.serial_numbers.iter().collect();
    if named.len() != wanted || command.serial_numbers.len() != wanted {
        return Err(reject(Rejected::Invalid(
            "serial_numbers_needed",
            format!("Name the pieces to take back: {}", left.join(", ")),
        )));
    }
    Ok(command.serial_numbers.clone())
}

/// Takes the finished pieces out of stock: free ones first, then those held for the line, which
/// waits for them again.
async fn unbook_finished(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    line: &OrderLine,
    built: Option<&ArticleVersion>,
    quantity: i32,
) -> Result<()> {
    let balance = crate::warehouse::pool_row(db, session, &line.stock, false)
        .await?
        .ok_or_else(inconsistent)?;
    let mut pool = Pool::read(&balance)?;
    let row = &line.row;
    let offered = ArticleVersion::read(row, "offeredVersion")?;
    let known = |version: &Option<&ArticleVersion>| {
        (pool.layers().iter()).any(|layer| layer.version.as_ref() == *version)
    };
    let version = Some(built.or(offered.as_ref()))
        .filter(known)
        .or_else(|| {
            (pool.layers().iter().map(|layer| layer.version.as_ref()))
                .find(|version| version.is_none_or(|version| version.label == INITIAL))
        })
        .flatten()
        .cloned();
    let held = quantity - pool.take_of(version.as_ref(), quantity);
    if held > 0 {
        let count = |field| row.get_i32(field).map_err(|_| inconsistent());
        let open = sales_order::plain_or_shipped(row);
        let mut hold = pool.held(row)?;
        if !open || hold.quantity(version.as_ref()) < held {
            let what = "This piece";
            return Err(if row.contains_key("assemblyOrderId") {
                gone(&building::Gone::Installed, what)
            } else if row.get_i32("shipped").is_ok_and(|shipped| shipped > 0) {
                gone(&building::Gone::Shipped, what)
            } else {
                conflict(
                    "not_in_stock",
                    "This piece is no longer free in stock; correct the stock instead",
                )
            });
        }
        hold.adjust(version.as_ref(), -held)?;
        pool.take_held(version.as_ref(), held)?;
        let (requested, reserved, outstanding) = (
            count("requested")?,
            count("reserved")?,
            count("outstanding")?,
        );
        let result = preview::reservations(db)
            .update_one(
                doc! {
                    "_id": row.get("_id"), "requested": requested, "reserved": reserved,
                    "outstanding": outstanding,
                },
                hold.update(doc! {
                    "outstanding": outstanding + held, "updatedAt": DateTime::now(),
                })?,
            )
            .session(&mut *session)
            .await?;
        if result.matched_count != 1 {
            return Err(Error::custom("reservation changed during the take-back"));
        }
    }
    let company = (scope.tenant, scope.organization);
    order_receipt::serve(session, db, company, &balance, pool).await?;
    Ok(())
}

/// Puts the parts back and holds them for the assembly order again.
async fn return_parts(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    (row, line): (&Document, &OpenLine),
    parts: Vec<(Option<ArticleVersion>, i32)>,
) -> Result<()> {
    let stock = row.get_document("stock").map_err(|_| inconsistent())?;
    let balance = crate::warehouse::pool_row(db, session, stock, true)
        .await?
        .ok_or_else(inconsistent)?;
    let mut pool = Pool::read(&balance)?;
    let mut quantity = 0;
    for (version, steps) in parts {
        if let Some(first) = pool.put(version.as_ref(), steps)? {
            adopt_holds(db, stock, &first.document(), session).await?;
        }
        quantity += steps;
    }
    crate::warehouse::put_home(db, session, &balance, quantity).await?;
    let requested = line.requested + quantity;
    let hold = pool.resize(row, requested)?;
    let mut set = doc! {
        "requested": requested, "outstanding": requested - hold.reserved,
        "updatedAt": DateTime::now(),
    };
    let shipped = line.shipped - quantity;
    if shipped < 0 {
        return Err(inconsistent());
    }
    if shipped > 0 {
        set.insert("shipped", shipped);
    }
    let mut update = hold.update(set)?;
    if shipped == 0 {
        // As if nothing was ever taken for the row.
        let unset = update.get_document_mut("$unset").map_err(Error::custom)?;
        unset.insert("shipped", "");
    }
    let result = preview::reservations(db)
        .update_one(
            doc! {
                "_id": row.get("_id"), "requested": line.requested, "reserved": line.reserved,
                "outstanding": line.outstanding,
            },
            update,
        )
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        return Err(Error::custom("reservation changed during the take-back"));
    }
    let company = (scope.tenant, scope.organization);
    order_receipt::serve(session, db, company, &balance, pool).await?;
    Ok(())
}

pub(super) async fn take_back_once(
    session: &mut ClientSession,
    db: &Database,
    (scope, id, command): (Scope, Uuid, &Command),
) -> Result<(Record, bool)> {
    let key = Key::new(scope, id);
    let mut record = records(db)
        .find_one(doc! {"_id": key.bson()?})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    let same = |back: &&TakeBack| back.command_id == command.command_id;
    if let Some(back) = record.take_backs.iter().find(same) {
        if back.completion_id != command.completion_id
            || back.quantity != command.quantity
            || back.requested_serial_numbers != command.serial_numbers
            || back.reason != command.reason
            || back.actor_id != scope.actor
        {
            return Err(conflict(
                "command_reused",
                "This take-back was already recorded with other facts",
            ));
        }
        return Ok((record, false));
    }
    let line = order_line(session, db, scope, record.sales_order_id, record.line_id).await?;
    // A line that only left its order is still built, for stock.
    let cancelled = (line.row.get_document("cancellation"))
        .is_ok_and(|cancellation| cancellation.get_str("kind") != Ok("changed"));
    if record.cancelled_at.is_some() || cancelled {
        return Err(conflict(
            "order_cancelled",
            "The Sales order was cancelled and nothing more is built; correct the stock instead",
        ));
    }
    let done = (record.completions.iter())
        .position(|done| done.command_id == command.completion_id)
        .ok_or_else(|| conflict("unknown_completion", "No such completion of this order"))?;
    let left = record.completions[done].quantity - record.completions[done].taken_back;
    // A number that is back already is the same mistake, however many pieces are left.
    if !record.completions[done].serial_numbers.is_empty() {
        let numbers: Vec<String> = (record.still_built(&record.completions[done]))
            .cloned()
            .collect();
        known(&numbers, command)?;
    }
    if command.quantity > left {
        return Err(reject(Rejected::Left(
            format!("Only {left} pieces of this completion are left to take back"),
            i64::from(left),
        )));
    }
    let serial_numbers = numbers(&record, &record.completions[done], command)?;
    for serial in &serial_numbers {
        let order = order_of(scope, &record);
        if let Some(where_to) = building::reopen(session, db, &order, serial).await? {
            return Err(gone(&where_to, serial));
        }
    }
    let version = record.article_version.as_ref();
    unbook_finished(session, db, scope, &line, version, command.quantity).await?;

    let taken_back_at = DateTime::now();
    let mut moved = vec![(line.stock.clone(), -command.quantity)];
    for index in 0..record.components.len() {
        let component = &record.components[index];
        let row = preview::reservations(db)
            .find_one(doc! {"_id": component_row_key(scope, &record, component.line_id)})
            .session(&mut *session)
            .await?
            .ok_or_else(inconsistent)?;
        let open = OpenLine::of(&row).ok_or_else(inconsistent)?;
        // The pieces come back without the parts that were never fitted: those of this completion
        // first, and all that the pieces still built do not account for.
        let late = late(&record, component, open.requested);
        let needed = component.per_unit * command.quantity;
        let others = component.per_unit * (record.completed - command.quantity);
        let missing = (record.completions[done].missing.iter_mut())
            .find(|missing| missing.line_id == component.line_id);
        let lacking = missing
            .as_ref()
            .map_or(0, |missing| missing.steps.min(late).min(needed))
            .max(late - others);
        if let Some(missing) = missing {
            missing.steps = (missing.steps - lacking).max(0);
        }
        let steps = needed - lacking;
        if steps > 0 {
            let parts = returned(&mut record.components[index], steps);
            return_parts(session, db, scope, (&row, &open), parts).await?;
            moved.push((
                row.get_document("stock")
                    .map_err(|_| inconsistent())?
                    .clone(),
                steps,
            ));
        }
    }
    for (index, (stock, delta)) in moved.iter().enumerate() {
        journal::book(
            session,
            db,
            journal::Booked {
                kind: journal::ASSEMBLY,
                id: command.command_id,
                line: index,
                stock,
                location: None,
                delta: *delta,
                actor: scope.actor,
                at: taken_back_at,
                number: None,
                reason: Some(&command.reason),
            },
        )
        .await?;
    }
    let before = record.completed;
    record.completed -= command.quantity;
    record.completions[done].taken_back += command.quantity;
    record.take_backs.push(TakeBack {
        command_id: command.command_id,
        completion_id: command.completion_id,
        quantity: command.quantity,
        requested_serial_numbers: command.serial_numbers.clone(),
        serial_numbers,
        reason: command.reason.clone(),
        actor_id: scope.actor,
        taken_back_at,
    });
    let result = records(db)
        .update_one(
            doc! {"_id": key.bson()?, "completed": before},
            doc! {"$set": {
                "completed": record.completed,
                "components": bson::to_bson(&record.components).map_err(Error::custom)?,
                "completions": bson::to_bson(&record.completions).map_err(Error::custom)?,
                "takeBacks": bson::to_bson(&record.take_backs).map_err(Error::custom)?,
            }},
        )
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        return Err(Error::custom("assembly order changed during the take-back"));
    }
    Ok((record, true))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Body {
    command_id: Uuid,
    completion_id: Uuid,
    quantity: Quantity,
    #[serde(default)]
    serial_numbers: Vec<String>,
    reason: String,
}

impl Body {
    pub(super) fn validate(self) -> std::result::Result<Command, String> {
        if self.command_id.is_nil() || self.completion_id.is_nil() {
            return Err("A take-back needs its own ID and that of the completion".into());
        }
        let quantity = counted(&self.quantity, MAX_PIECES)
            .ok_or("The quantity must be whole pieces in the count unit")?;
        let reason = self.reason.trim().to_owned();
        if reason.is_empty() || reason.chars().count() > MAX_REASON {
            return Err(format!("Say why in 1 to {MAX_REASON} characters"));
        }
        Ok(Command {
            command_id: self.command_id,
            completion_id: self.completion_id,
            quantity,
            serial_numbers: self.serial_numbers,
            reason,
        })
    }
}

/// Whoever may plan assembly orders and report pieces may take a report back; a program that only
/// reports cannot.
pub(super) async fn take_back(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
    payload: std::result::Result<Json<Body>, JsonRejection>,
) -> std::result::Result<(StatusCode, Json<AssemblyView>), Refusal> {
    authorize(&state.auth, &headers, READ).map_err(refuse)?;
    authorize(&state.auth, &headers, CREATE).map_err(refuse)?;
    let scope = authorize(&state.auth, &headers, COMPLETE).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let Json(body) = payload.map_err(|_| refuse(StatusCode::BAD_REQUEST))?;
    let command = body.validate().map_err(invalid)?;
    let db = &state.db;
    let (record, created) = bounded(stock_admission::transaction(
        db,
        (db, (scope, assembly, &command)),
        |session, (db, command)| take_back_once(session, db, *command).boxed(),
    ))
    .await?;
    let view = bounded(view(db, scope, &record)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}
