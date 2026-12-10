use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_lite::StreamExt;
use iroh::{Endpoint, Watcher};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::ui::UiNetworkStatus;

#[uniffi::export(callback_interface)]
pub trait NetworkStatusListener: Send + Sync {
    fn on_status_changed(&self, status: UiNetworkStatus);
}

#[derive(Clone, Debug)]
pub(in crate::network) struct NwStatusHandle {
    snapshot_sender: Arc<watch::Sender<UiNetworkStatus>>,
    has_listener: Arc<AtomicBool>,
    tasks: Arc<Mutex<JoinSet<()>>>,
}

impl NwStatusHandle {
    pub(in crate::network) fn spawn(endpoint: Endpoint) -> Self {
        Self::start(Some(endpoint))
    }

    #[cfg(test)]
    pub(in crate::network) fn spawn_without_endpoint() -> Self {
        Self::start(None)
    }

    fn start(endpoint: Option<Endpoint>) -> Self {
        let snapshot_sender = Arc::new(
            watch::channel(UiNetworkStatus {
                home_relay_connected: false,
                relay_address_count: 0,
                direct_address_count: 0,
                gossip_session_count: 0,
            })
            .0,
        );

        let mut tasks = JoinSet::new();
        if let Some(endpoint) = endpoint {
            spawn_watchers(&mut tasks, endpoint, snapshot_sender.clone());
        }

        Self {
            snapshot_sender,
            has_listener: Arc::new(AtomicBool::new(false)),
            tasks: Arc::new(Mutex::new(tasks)),
        }
    }

    pub(in crate::network) async fn set_gossip_session_count(&self, count: u32) -> Result<()> {
        self.snapshot_sender.send_if_modified(|snapshot| {
            if snapshot.gossip_session_count == count {
                return false;
            }
            tracing::info!(count, "active gossip session count changed");
            snapshot.gossip_session_count = count;
            true
        });
        Ok(())
    }

    pub(in crate::network) fn subscribe(&self) -> watch::Receiver<UiNetworkStatus> {
        self.snapshot_sender.subscribe()
    }

    pub(in crate::network) fn snapshot(&self) -> UiNetworkStatus {
        self.snapshot_sender.borrow().clone()
    }

    pub(in crate::network) async fn register_listener(
        &self,
        listener: Box<dyn NetworkStatusListener>,
    ) -> Result<()> {
        if self.has_listener.swap(true, Ordering::AcqRel) {
            anyhow::bail!("network status listener already registered");
        }

        let listener: Arc<dyn NetworkStatusListener> = listener.into();
        let mut snapshots = self.subscribe();
        listener.on_status_changed(snapshots.borrow_and_update().clone());

        self.tasks
            .lock()
            .expect("network status tasks lock poisoned")
            .spawn(async move {
                while snapshots.changed().await.is_ok() {
                    listener.on_status_changed(snapshots.borrow_and_update().clone());
                }
            });
        Ok(())
    }

    pub(in crate::network) async fn shutdown(&self) -> Result<()> {
        self.tasks
            .lock()
            .expect("network status tasks lock poisoned")
            .abort_all();
        Ok(())
    }
}

fn publish_home_relay_connected(sender: &watch::Sender<UiNetworkStatus>, connected: bool) {
    sender.send_if_modified(|snapshot| {
        if snapshot.home_relay_connected == connected {
            return false;
        }
        tracing::info!(connected, "home relay connection changed");
        snapshot.home_relay_connected = connected;
        true
    });
}

fn publish_address_counts(sender: &watch::Sender<UiNetworkStatus>, relay: u32, direct: u32) {
    sender.send_if_modified(|snapshot| {
        if snapshot.relay_address_count == relay && snapshot.direct_address_count == direct {
            return false;
        }
        tracing::debug!(relay, direct, "network address set changed");
        snapshot.relay_address_count = relay;
        snapshot.direct_address_count = direct;
        true
    });
}

/// Spawns the endpoint watchers as one task that stops when `endpoint` closes.
fn spawn_watchers(
    tasks: &mut JoinSet<()>,
    endpoint: Endpoint,
    snapshot_sender: Arc<watch::Sender<UiNetworkStatus>>,
) {
    let endpoint_closed = endpoint.closed();
    let relay_endpoint = endpoint.clone();
    let relay_sender = snapshot_sender.clone();
    tasks.spawn(async move {
        endpoint_closed
            .run_until(futures_lite::future::zip(
                forward_endpoint_addresses(endpoint, snapshot_sender),
                forward_home_relay_connection(relay_endpoint, relay_sender),
            ))
            .await;
    });
}

async fn forward_home_relay_connection(
    endpoint: Endpoint,
    snapshot_sender: Arc<watch::Sender<UiNetworkStatus>>,
) {
    let mut relay_updates = endpoint.home_relay_status().stream();

    while let Some(relays) = relay_updates.next().await {
        let connected = relays.iter().any(|relay| relay.is_connected());
        publish_home_relay_connected(&snapshot_sender, connected);
    }
}

async fn forward_endpoint_addresses(
    endpoint: Endpoint,
    snapshot_sender: Arc<watch::Sender<UiNetworkStatus>>,
) {
    let mut address_updates = endpoint.watch_addr().stream();

    while let Some(address) = address_updates.next().await {
        let relay = u32::try_from(address.relay_urls().count()).unwrap_or(u32::MAX);
        let direct = u32::try_from(address.ip_addrs().count()).unwrap_or(u32::MAX);
        publish_address_counts(&snapshot_sender, relay, direct);
    }
}
