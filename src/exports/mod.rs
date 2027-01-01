#[cfg(any(test, not(feature = "desktop")))]
mod bitcoin;

#[cfg(any(
    test,
    all(
        feature = "server",
        any(
            all(not(test), not(feature = "desktop")),
            all(test, not(bitgarth_db_unit_only))
        )
    )
))]
pub(crate) mod hledger;

#[cfg(any(test, not(feature = "desktop")))]
pub(crate) mod transaction_csv;
