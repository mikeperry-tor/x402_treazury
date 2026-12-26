//! Deterministic backends without an advisory destination reader.
use x402_treazury::rotation::funding::CreditObservation;

pub async fn observe(
    preparing: bool,
    stop: tokio_util::sync::CancellationToken,
    read: impl std::future::Future<Output = anyhow::Result<()>>,
) -> Option<CreditObservation> {
    let result = if preparing {
        Ok(())
    } else {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            result = read => result,
        }
    };
    Some(CreditObservation {
        result,
        next_due: None,
    })
}
