use super::client::CoingeckoError;
use crate::db::prices_db::shared_history;
use crate::models::UserId;
use rusqlite::Connection;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(super) static KEYLESS_SCHEDULE: LazyLock<Mutex<KeylessSchedule>> =
    LazyLock::new(|| Mutex::new(KeylessSchedule::default()));

#[derive(Default)]
pub(super) struct KeylessSchedule {
    next_start: Option<Instant>,
    pub(super) retry_at: i64,
}

impl KeylessSchedule {
    pub(super) fn wait_time(
        &self,
        now: Instant,
        utc_seconds: i64,
        persisted: i64,
    ) -> Result<Duration, CoingeckoError> {
        let retry_at = self.retry_at.max(persisted);
        if retry_at > utc_seconds {
            return Err(CoingeckoError::Cooldown { retry_at });
        }
        Ok(self
            .next_start
            .map_or(Duration::ZERO, |next| next.saturating_duration_since(now)))
    }

    pub(super) fn record_dispatch(&mut self, now: Instant) {
        self.next_start = Some(now + Duration::from_secs(12));
    }
}

/// Recheck revocable permission at dispatch, after waiting for the public slot.
#[derive(Clone, Copy)]
pub(crate) enum KeylessAccess {
    CatalogGenerator,
    ExplicitLookup,
    UserSetting(UserId),
    UserHistory(UserId),
    SharedHistory,
}

impl KeylessAccess {
    pub(crate) fn lookup(user_id: UserId, explicit: bool) -> Self {
        if explicit {
            Self::ExplicitLookup
        } else {
            Self::UserSetting(user_id)
        }
    }

    pub(super) fn cooldown_db(self) -> Result<Option<Connection>, CoingeckoError> {
        if matches!(self, Self::CatalogGenerator) {
            return Ok(None);
        }
        crate::db::open_migrated_prices_db()
            .map(Some)
            .map_err(|_| CoingeckoError::ScheduleUnavailable)
    }

    /// Hold the dispatch lock through the HTTP response so a concurrent request observes
    /// its cooldown. Release the lock while waiting for ordinary spacing.
    pub(super) fn dispatch<T>(
        self,
        schedule: &Mutex<KeylessSchedule>,
        db: Option<&Connection>,
        send: impl FnOnce() -> Result<T, CoingeckoError>,
    ) -> Result<T, CoingeckoError> {
        let mut waited_for_slot = false;
        loop {
            let mut state = schedule
                .lock()
                .map_err(|_| CoingeckoError::ScheduleUnavailable)?;
            let persisted = db
                .map(shared_history::public_retry_at)
                .transpose()
                .map_err(|_| CoingeckoError::ScheduleUnavailable)?
                .unwrap_or(0);
            let now = jiff::Timestamp::now();
            let wait = state.wait_time(Instant::now(), now.as_second(), persisted)?;
            if !wait.is_zero() {
                drop(state);
                // History workers can release their job/commit locks and reschedule.
                // Interactive requests wait for one slot, then yield under contention.
                if waited_for_slot || matches!(self, Self::SharedHistory | Self::UserHistory(_)) {
                    let due = now + wait;
                    let retry_at = due.as_second() + i64::from(due.subsec_nanosecond() != 0);
                    return Err(CoingeckoError::Paced { retry_at });
                }
                waited_for_slot = true;
                std::thread::sleep(wait);
                continue;
            }
            self.check()?;
            state.record_dispatch(Instant::now());
            let result = send();
            if let Err(CoingeckoError::ProviderCooldown { retry_at }) = result {
                state.retry_at = retry_at;
                if let Some(conn) = db
                    && let Err(err) = shared_history::set_public_retry_at(conn, retry_at)
                {
                    dioxus::logger::tracing::error!(
                        provider = "coingecko",
                        sqlite_code = err.sqlite_error().map(|code| code.extended_code),
                        "provider cooldown active in memory; failed to persist deadline"
                    );
                }
            }
            return result;
        }
    }

    fn check(self) -> Result<(), CoingeckoError> {
        let enabled = match self {
            Self::CatalogGenerator | Self::ExplicitLookup => return Ok(()),
            Self::UserSetting(user) | Self::UserHistory(user) => {
                crate::db::get_price_fetching_enabled(user)
            }
            Self::SharedHistory => crate::db::any_price_fetching_enabled(),
        }
        .map_err(|_| CoingeckoError::ScheduleUnavailable)?;
        if enabled {
            Ok(())
        } else {
            Err(CoingeckoError::AccessRevoked)
        }
    }
}

#[cfg(all(test, feature = "db-tests"))]
mod tests {
    use super::*;

    #[test]
    fn cooldown_from_one_operation_survives_a_new_dispatch_schedule() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE public_history_backoff(singleton INTEGER PRIMARY KEY, retry_at INTEGER NOT NULL)").unwrap();
        let schedule = Mutex::new(KeylessSchedule::default());
        let retry_at = jiff::Timestamp::now().as_second() + 900;
        let sent = KeylessAccess::ExplicitLookup.dispatch::<()>(&schedule, Some(&db), || {
            Err(CoingeckoError::ProviderCooldown { retry_at })
        });
        assert!(matches!(sent, Err(CoingeckoError::ProviderCooldown { .. })));
        let restarted = Mutex::new(KeylessSchedule::default());
        let skipped = KeylessAccess::SharedHistory.dispatch::<()>(&restarted, Some(&db), || {
            panic!("dispatch during persisted cooldown")
        });
        assert!(
            matches!(skipped, Err(CoingeckoError::Cooldown { retry_at: deadline }) if deadline == retry_at)
        );
    }
}
