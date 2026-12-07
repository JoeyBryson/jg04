use anyhow::{Context, Result};
use futures_lite::StreamExt;
use iroh::endpoint::RelayStatus;
use iroh::{Endpoint, EndpointAddr, Watcher};
use tokio::sync::oneshot;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::ui::{UiNetworkStatus, UiRelayStatus};

#[uniffi::export(callback_interface)]
pub trait NetworkStatusListener: Send + Sync {
    fn on_status_changed(&self, status: UiNetworkStatus);
}

#[derive(Clone, Debug)]
pub(in crate::network) struct NetworkStatusHandle {
    updates: mpsc::Sender<NetworkStatusUpdate>,
    snapshots: watch::Receiver<UiNetworkStatus>,
}

enum NetworkStatusUpdate {
    Relay(Option<UiRelayStatus>),
    AddressCounts {
        relay: u32,
        direct: u32,
    },
    GossipSessionCount(u32),
    RegisterListener {
        listener: Box<dyn NetworkStatusListener>,
        reply: oneshot::Sender<Result<()>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct NetworkStatusActor {
    snapshots: watch::Sender<UiNetworkStatus>,
    watchers: JoinSet<()>,
    listener_registered: bool,
}

impl NetworkStatusHandle {
    pub(in crate::network) fn spawn(endpoint: Endpoint) -> Self {
        Self::start(Some(endpoint))
    }

    #[cfg(test)]
    pub(in crate::network) fn spawn_without_endpoint() -> Self {
        Self::start(None)
    }

    fn start(endpoint: Option<Endpoint>) -> Self {
        let (updates, update_receiver) = mpsc::channel(32);
        let (snapshots, snapshot_receiver) = watch::channel(UiNetworkStatus {
            relay: None,
            relay_address_count: 0,
            direct_address_count: 0,
            gossip_session_count: 0,
        });

        let watchers = spawn_watchers(endpoint, updates.clone());
        tokio::spawn(
            NetworkStatusActor {
                snapshots,
                watchers,
                listener_registered: false,
            }
            .run(update_receiver),
        );

        Self {
            updates,
            snapshots: snapshot_receiver,
        }
    }

    pub(in crate::network) async fn set_relay(&self, relay: Option<UiRelayStatus>) -> Result<()> {
        self.updates
            .send(NetworkStatusUpdate::Relay(relay))
            .await
            .context("network status actor stopped before relay update")
    }

    pub(in crate::network) async fn set_address_counts(
        &self,
        relay: u32,
        direct: u32,
    ) -> Result<()> {
        self.updates
            .send(NetworkStatusUpdate::AddressCounts { relay, direct })
            .await
            .context("network status actor stopped before address update")
    }

    pub(in crate::network) async fn set_gossip_session_count(&self, count: u32) -> Result<()> {
        self.updates
            .send(NetworkStatusUpdate::GossipSessionCount(count))
            .await
            .context("network status actor stopped before session-count update")
    }

    pub(in crate::network) fn subscribe(&self) -> watch::Receiver<UiNetworkStatus> {
        self.snapshots.clone()
    }

    pub(in crate::network) fn snapshot(&self) -> UiNetworkStatus {
        self.snapshots.borrow().clone()
    }

    pub(in crate::network) async fn register_listener(
        &self,
        listener: Box<dyn NetworkStatusListener>,
    ) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.updates
            .send(NetworkStatusUpdate::RegisterListener { listener, reply })
            .await
            .context("network status actor stopped before listener registration")?;
        receiver
            .await
            .context("network status actor stopped during listener registration")?
    }

    pub(in crate::network) async fn shutdown(&self) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.updates
            .send(NetworkStatusUpdate::Shutdown { reply })
            .await
            .context("network status actor stopped before shutdown request")?;
        receiver
            .await
            .context("network status actor stopped during shutdown")
    }
}

impl NetworkStatusActor {
    async fn run(mut self, mut updates: mpsc::Receiver<NetworkStatusUpdate>) {
        while let Some(update) = updates.recv().await {
            match update {
                NetworkStatusUpdate::RegisterListener { listener, reply } => {
                    self.register_listener(listener, reply);
                }
                NetworkStatusUpdate::Shutdown { reply } => {
                    self.shutdown_watchers().await;
                    let _ = reply.send(());
                    return;
                }
                update => self.publish(update),
            }
        }

        self.shutdown_watchers().await;
    }

    fn publish(&self, update: NetworkStatusUpdate) {
        self.snapshots.send_if_modified(|snapshot| {
            let previous = snapshot.clone();

            match update {
                NetworkStatusUpdate::Relay(relay) => {
                    if snapshot.relay != relay {
                        match relay.as_ref() {
                            Some(relay) if relay.connected => {
                                tracing::info!(
                                    relay = %relay.url,
                                    "home relay connected"
                                );
                            }
                            Some(relay) => {
                                tracing::warn!(
                                    relay = %relay.url,
                                    "home relay disconnected"
                                );
                            }
                            None => {
                                tracing::info!("home relay unavailable");
                            }
                        }
                    }
                    snapshot.relay = relay;
                }
                NetworkStatusUpdate::AddressCounts { relay, direct } => {
                    if snapshot.relay_address_count != relay
                        || snapshot.direct_address_count != direct
                    {
                        tracing::debug!(relay, direct, "network address set changed");
                    }
                    snapshot.relay_address_count = relay;
                    snapshot.direct_address_count = direct;
                }
                NetworkStatusUpdate::GossipSessionCount(count) => {
                    if snapshot.gossip_session_count != count {
                        tracing::info!(count, "active gossip session count changed");
                    }
                    snapshot.gossip_session_count = count;
                }
                NetworkStatusUpdate::RegisterListener { .. }
                | NetworkStatusUpdate::Shutdown { .. } => unreachable!(),
            }

            *snapshot != previous
        });
    }

    async fn shutdown_watchers(&mut self) {
        self.watchers.abort_all();
        self.watchers.shutdown().await;
    }

    fn register_listener(
        &mut self,
        listener: Box<dyn NetworkStatusListener>,
        reply: oneshot::Sender<Result<()>>,
    ) {
        if self.listener_registered {
            let _ = reply.send(Err(anyhow::anyhow!(
                "network status listener already registered"
            )));
            return;
        }

        self.listener_registered = true;
        let listener: std::sync::Arc<dyn NetworkStatusListener> = listener.into();
        let mut snapshots = self.snapshots.subscribe();

        self.watchers.spawn(async move {
            listener.on_status_changed(snapshots.borrow_and_update().clone());
            let _ = reply.send(Ok(()));

            while snapshots.changed().await.is_ok() {
                listener.on_status_changed(snapshots.borrow_and_update().clone());
            }
        });
    }
}

fn spawn_watchers(
    endpoint: Option<Endpoint>,
    updates: mpsc::Sender<NetworkStatusUpdate>,
) -> JoinSet<()> {
    let mut watchers = JoinSet::new();
    let Some(endpoint) = endpoint else {
        return watchers;
    };

    let relay_endpoint = endpoint.clone();
    let relay_updates = updates.clone();
    watchers.spawn(async move {
        relay_endpoint
            .closed()
            .run_until(watch_relay_status(relay_endpoint.clone(), relay_updates))
            .await;
    });

    watchers.spawn(async move {
        endpoint
            .closed()
            .run_until(watch_address_status(endpoint.clone(), updates))
            .await;
    });

    watchers
}

async fn watch_relay_status(endpoint: Endpoint, updates: mpsc::Sender<NetworkStatusUpdate>) {
    let mut relay_updates = endpoint.home_relay_status().stream();

    while let Some(relays) = relay_updates.next().await {
        log_relay_errors(&relays);

        if updates
            .send(NetworkStatusUpdate::Relay(to_ui_relay(&relays)))
            .await
            .is_err()
        {
            break;
        }
    }
}

fn log_relay_errors(relays: &[RelayStatus]) {
    for relay in relays {
        if relay.is_connected() {
            continue;
        }

        if let Some(error) = relay.last_error() {
            tracing::warn!(
                relay = %relay.url(),
                %error,
                "home relay is disconnected"
            );
        }
    }
}

fn to_ui_relay(relays: &[RelayStatus]) -> Option<UiRelayStatus> {
    relays
        .iter()
        .find(|relay| relay.is_connected())
        .or_else(|| relays.first())
        .map(|relay| UiRelayStatus {
            url: relay.url().to_string(),
            connected: relay.is_connected(),
        })
}

async fn watch_address_status(endpoint: Endpoint, updates: mpsc::Sender<NetworkStatusUpdate>) {
    let mut address_updates = endpoint.watch_addr().stream();

    while let Some(address) = address_updates.next().await {
        let (relay, direct) = address_counts(&address);

        if updates
            .send(NetworkStatusUpdate::AddressCounts { relay, direct })
            .await
            .is_err()
        {
            break;
        }
    }
}

fn address_counts(address: &EndpointAddr) -> (u32, u32) {
    let relay = u32::try_from(address.relay_urls().count()).unwrap_or(u32::MAX);
    let direct = u32::try_from(address.ip_addrs().count()).unwrap_or(u32::MAX);
    (relay, direct)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc;

    use super::*;

    struct RecordingListener {
        snapshots: mpsc::UnboundedSender<UiNetworkStatus>,
    }

    impl NetworkStatusListener for RecordingListener {
        fn on_status_changed(&self, status: UiNetworkStatus) {
            let _ = self.snapshots.send(status);
        }
    }

    fn listener() -> (
        Box<dyn NetworkStatusListener>,
        mpsc::UnboundedReceiver<UiNetworkStatus>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (Box::new(RecordingListener { snapshots: sender }), receiver)
    }

    async fn next_snapshot(
        receiver: &mut mpsc::UnboundedReceiver<UiNetworkStatus>,
    ) -> Result<UiNetworkStatus> {
        tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("listener channel closed"))
    }

    #[tokio::test]
    async fn late_subscriber_receives_the_retained_complete_snapshot() -> Result<()> {
        let status = NetworkStatusHandle::spawn_without_endpoint();
        let mut observer = status.subscribe();

        status
            .set_relay(Some(UiRelayStatus {
                url: "https://relay.example".to_string(),
                connected: true,
            }))
            .await?;
        status.set_address_counts(1, 2).await?;
        status.set_gossip_session_count(3).await?;

        loop {
            observer.changed().await?;
            let snapshot = observer.borrow_and_update();
            if snapshot.relay.is_some()
                && snapshot.relay_address_count == 1
                && snapshot.direct_address_count == 2
                && snapshot.gossip_session_count == 3
            {
                break;
            }
        }

        let snapshot = status.subscribe().borrow().clone();
        assert_eq!(snapshot, status.snapshot());
        assert_eq!(
            snapshot,
            UiNetworkStatus {
                relay: Some(UiRelayStatus {
                    url: "https://relay.example".to_string(),
                    connected: true,
                }),
                relay_address_count: 1,
                direct_address_count: 2,
                gossip_session_count: 3,
            }
        );

        Ok(())
    }

    #[tokio::test]
    async fn typed_updates_replace_one_complete_snapshot() -> Result<()> {
        let status = NetworkStatusHandle::spawn_without_endpoint();
        let mut subscriber = status.subscribe();

        status.set_address_counts(2, 4).await?;
        subscriber.changed().await?;
        let addresses = subscriber.borrow_and_update().clone();
        assert_eq!(addresses.relay_address_count, 2);
        assert_eq!(addresses.direct_address_count, 4);
        assert!(addresses.relay.is_none());

        status
            .set_relay(Some(UiRelayStatus {
                url: "https://relay.example".to_string(),
                connected: false,
            }))
            .await?;
        subscriber.changed().await?;
        let disconnected = subscriber.borrow_and_update().clone();
        assert_eq!(disconnected.relay_address_count, 2);
        assert_eq!(disconnected.direct_address_count, 4);
        assert_eq!(
            disconnected.relay,
            Some(UiRelayStatus {
                url: "https://relay.example".to_string(),
                connected: false,
            })
        );
        assert_eq!(disconnected.gossip_session_count, 0);

        status.set_gossip_session_count(5).await?;
        subscriber.changed().await?;
        let sessions = subscriber.borrow_and_update().clone();
        assert_eq!(
            sessions,
            UiNetworkStatus {
                relay: disconnected.relay,
                relay_address_count: 2,
                direct_address_count: 4,
                gossip_session_count: 5,
            }
        );

        Ok(())
    }

    #[tokio::test]
    async fn late_listener_replays_snapshot_and_duplicate_registration_fails() -> Result<()> {
        let status = NetworkStatusHandle::spawn_without_endpoint();
        status.set_gossip_session_count(2).await?;

        let (late_listener, mut snapshots) = listener();
        status.register_listener(late_listener).await?;

        assert_eq!(
            next_snapshot(&mut snapshots).await?,
            UiNetworkStatus {
                relay: None,
                relay_address_count: 0,
                direct_address_count: 0,
                gossip_session_count: 2,
            }
        );

        let (duplicate, mut duplicate_snapshots) = listener();
        let error = status
            .register_listener(duplicate)
            .await
            .expect_err("second listener should be rejected");
        assert!(
            error.to_string().contains("listener already registered"),
            "unexpected error: {error:#}"
        );
        assert!(!matches!(
            tokio::time::timeout(Duration::from_millis(20), duplicate_snapshots.recv()).await,
            Ok(Some(_))
        ));

        status.set_gossip_session_count(3).await?;
        assert_eq!(next_snapshot(&mut snapshots).await?.gossip_session_count, 3);

        status.shutdown().await
    }

    #[tokio::test]
    async fn listeners_are_isolated_per_status_owner() -> Result<()> {
        let first = NetworkStatusHandle::spawn_without_endpoint();
        let second = NetworkStatusHandle::spawn_without_endpoint();
        let (first_listener, mut first_snapshots) = listener();
        let (second_listener, mut second_snapshots) = listener();

        first.register_listener(first_listener).await?;
        second.register_listener(second_listener).await?;
        next_snapshot(&mut first_snapshots).await?;
        next_snapshot(&mut second_snapshots).await?;

        first.set_gossip_session_count(1).await?;
        assert_eq!(
            next_snapshot(&mut first_snapshots)
                .await?
                .gossip_session_count,
            1
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), second_snapshots.recv())
                .await
                .is_err()
        );
        assert_eq!(second.snapshot().gossip_session_count, 0);

        first.shutdown().await?;
        second.shutdown().await
    }
}
