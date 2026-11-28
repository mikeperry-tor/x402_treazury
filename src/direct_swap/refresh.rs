//! One retained provider read and Store publication per direct operation.
use super::*;
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

type StatusResult = Result<ProviderObservation, Arc<anyhow::Error>>;
type StatusSender = watch::Sender<Option<StatusResult>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProviderObservation {
    Pending,
    Terminal,
    Refunded,
}

impl ProviderObservation {
    pub(super) fn terminal(self) -> bool {
        self != Self::Pending
    }
}

#[derive(Default)]
pub(super) struct ProviderRefresh {
    active: Mutex<HashMap<String, StatusSender>>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl ProviderRefresh {
    fn active(&self) -> std::sync::MutexGuard<'_, HashMap<String, StatusSender>> {
        self.active
            .lock()
            .expect("direct provider refresh registry")
    }
}

impl Service {
    pub(crate) fn stop_provider_reads(&self) {
        let _active = self.provider_refresh.active();
        self.provider_refresh.stop.cancel();
        self.provider_refresh.tasks.close();
    }

    pub(crate) async fn drain_provider_writes(&self) {
        self.provider_refresh.tasks.wait().await;
    }

    pub(super) fn provider_reads_stopped(&self) -> &CancellationToken {
        &self.provider_refresh.stop
    }

    pub(super) async fn refresh_provider(
        &self,
        owner: &str,
        id: &str,
    ) -> Result<ProviderObservation> {
        // Authenticate before joining an in-flight result for this exact ID.
        let (owner, id) = (owner.to_owned(), id.to_owned());
        let (operation, identity) = self
            .store
            .call_retrying(move |s| s.direct_provider_capture(&owner, &id))
            .await?;
        let client = self.near()?.client.clone();
        let mut receiver = {
            let mut active = self.provider_refresh.active();
            if let Some(sender) = active.get(&operation.id) {
                sender.subscribe()
            } else {
                ensure!(
                    !self.provider_reads_stopped().is_cancelled(),
                    "direct provider observation stopped"
                );
                let (sender, receiver) = watch::channel(None);
                active.insert(operation.id.clone(), sender.clone());
                let service = self.clone();
                let mut owner = RefreshOwner {
                    id: Some(operation.id.clone()),
                    refresh: self.provider_refresh.clone(),
                };
                self.provider_refresh.tasks.spawn(async move {
                    let result = service.read_and_publish(operation, identity, client).await;
                    // Publish and remove ownership before a subsequent caller can join.
                    let mut active = owner.refresh.active();
                    sender.send_replace(Some(result.map_err(Arc::new)));
                    if let Some(id) = owner.id.take() {
                        active.remove(&id);
                    }
                });
                receiver
            }
        };
        let result = receiver
            .wait_for(|result| result.is_some())
            .await
            .context("direct provider observation owner stopped")?;
        match result.as_ref().expect("provider observation completed") {
            Ok(observation) => Ok(*observation),
            Err(error) => Err(anyhow::Error::msg(error.to_string())),
        }
    }

    #[cfg(test)]
    pub(super) fn provider_waiters(&self, id: &str) -> usize {
        self.provider_refresh
            .active()
            .get(id)
            .map_or(0, StatusSender::receiver_count)
    }

    async fn read_and_publish(
        &self,
        operation: DirectOperation,
        identity: crate::network::IsolationId,
        client: NearClient,
    ) -> Result<ProviderObservation> {
        let quote =
            serde_json::from_value(operation.quote.clone().context("missing saved quote")?)?;
        let stop = self.provider_reads_stopped();
        let provider = tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("direct provider observation stopped"),
            result = route::status(&client, &identity, &quote) => result?,
        };
        let refunded = provider["status"] == "REFUNDED";
        let status = json!({"provider":provider,"observed_at":crate::rotation::base::now().ok()});
        let terminal = self
            .store
            .publish_direct_status(operation, status, stop)
            .await?;
        Ok(match (terminal, refunded) {
            (_, true) => ProviderObservation::Refunded,
            (true, false) => ProviderObservation::Terminal,
            (false, false) => ProviderObservation::Pending,
        })
    }
}

struct RefreshOwner {
    id: Option<String>,
    refresh: Arc<ProviderRefresh>,
}

impl Drop for RefreshOwner {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.refresh.active().remove(id);
        }
    }
}
