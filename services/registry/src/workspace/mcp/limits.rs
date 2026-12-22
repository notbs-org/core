//! What keeps one program, person or stalled connection from holding up the others.
use axum::{
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::StatusCode,
};
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout},
};
use uuid::Uuid;

const MINUTE: Duration = Duration::from_secs(60);
/// Calls run at once, so that programs never starve the Workspace, and of these per person.
const TURNS: usize = 4;
const TURNS_PER_PERSON: usize = 2;
/// How long a call waits for its turn, and how long a request may take to arrive.
const PATIENCE: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Counts per key in the current minute.
pub(super) struct Limiter<K>(Mutex<HashMap<K, (Instant, u32)>>);

impl<K: Eq + Hash> Limiter<K> {
    pub(super) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    pub(super) fn allow(&self, key: K, maximum: u32) -> bool {
        let now = Instant::now();
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        counts.retain(|_, (since, _)| now.duration_since(*since) < MINUTE);
        let (_, count) = counts.entry(key).or_insert((now, 0));
        *count += 1;
        *count <= maximum
    }
}

/// Who may run a call now.
pub(super) struct Turns {
    all: Arc<Semaphore>,
    people: Mutex<HashMap<Uuid, Arc<Semaphore>>>,
}

/// Held while a call runs.
pub(super) struct Turn {
    _own: OwnedSemaphorePermit,
    _shared: OwnedSemaphorePermit,
}

impl Turns {
    pub(super) fn new() -> Self {
        Self {
            all: Arc::new(Semaphore::new(TURNS)),
            people: Mutex::new(HashMap::new()),
        }
    }

    /// The person's own turn first: calls that wait for it take none of the shared ones.
    pub(super) async fn take(&self, person: Uuid) -> Option<Turn> {
        let own = {
            let mut people = self.people.lock().unwrap_or_else(PoisonError::into_inner);
            // Only this map knows a semaphore that nobody holds or waits for.
            people.retain(|_, own| Arc::strong_count(own) > 1);
            people
                .entry(person)
                .or_insert_with(|| Arc::new(Semaphore::new(TURNS_PER_PERSON)))
                .clone()
        };
        timeout(PATIENCE, async {
            Some(Turn {
                _own: own.acquire_owned().await.ok()?,
                _shared: self.all.clone().acquire_owned().await.ok()?,
            })
        })
        .await
        .ok()
        .flatten()
    }
}

/// The request with its whole body read, so that a slow sender keeps nobody waiting.
pub(super) async fn received(request: Request) -> Result<Request, StatusCode> {
    let (parts, body) = request.into_parts();
    let body: Bytes = timeout(PATIENCE, to_bytes(body, MAX_REQUEST_BYTES))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    Ok(Request::from_parts(parts, Body::from(body)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{StreamExt, stream};

    const ALICE: Uuid = Uuid::from_u128(1);
    const BOB: Uuid = Uuid::from_u128(2);

    #[test]
    fn a_program_is_limited_per_minute_and_person() {
        let limiter = Limiter::new();
        for _ in 0..3 {
            assert!(limiter.allow((ALICE, "p"), 3));
        }
        assert!(!limiter.allow((ALICE, "p"), 3));
        assert!(limiter.allow((BOB, "p"), 3));
        assert!(limiter.allow((ALICE, "q"), 3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_person_with_many_slow_calls_leaves_turns_to_others() {
        let turns = Arc::new(Turns::new());
        let slow: Vec<_> = (0..20)
            .map(|_| {
                let turns = turns.clone();
                tokio::spawn(async move {
                    let turn = turns.take(ALICE).await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    turn.is_some()
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let started = Instant::now();
        let bob = turns.take(BOB).await;
        assert!(bob.is_some());
        assert!(started.elapsed() < Duration::from_millis(1), "Bob waited");
        let mut ran = 0;
        for call in slow {
            ran += usize::from(call.await.unwrap());
        }
        assert_eq!(ran, TURNS_PER_PERSON);
        // Once nobody holds a turn, the person is forgotten and may call again.
        assert!(turns.take(ALICE).await.is_some());
        drop(bob);
        assert!(turns.take(Uuid::from_u128(3)).await.is_some());
        assert_eq!(turns.people.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_is_given_up_and_a_large_one_refused() {
        let request = |body| Request::new(body);
        let stalled = Body::from_stream(
            stream::iter([Ok::<_, std::io::Error>("{")]).chain(stream::pending()),
        );
        assert_eq!(
            received(request(stalled)).await.unwrap_err(),
            StatusCode::REQUEST_TIMEOUT
        );
        let large = Body::from(vec![b' '; MAX_REQUEST_BYTES + 1]);
        assert_eq!(
            received(request(large)).await.unwrap_err(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert!(received(request(Body::from("{}"))).await.is_ok());
    }
}
