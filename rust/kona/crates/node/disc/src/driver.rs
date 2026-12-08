//! Discovery Module.

use backon::{ExponentialBuilder, RetryableWithContext};
use derive_more::Debug;
use discv5::{Config, Discv5, Enr, NodeContact, kbucket::NodeStatus};
use enr::NodeId;
use kona_peers::{
    AllowedSubnets, BootNode, BootNodes, BootStore, BootStoreEntry, BootStoreError, CanonicalIp,
    EnrValidation, enr_to_peer_id, peer_id_to_node_id,
};
use libp2p::{Multiaddr, multiaddr::Protocol};
use rand::seq::SliceRandom;
use std::{
    cmp::Reverse,
    collections::HashMap,
    fmt,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    time::SystemTime,
};
use tokio::{
    sync::mpsc::{self, channel, error::TrySendError},
    task::JoinHandle,
    time::{Duration, sleep},
};
use tracing::Instrument;

use crate::{
    AdvertiseTcpPortError, Discv5Builder, Discv5Handler, HandlerRequest, LocalNode, PeerRequest,
    filter::{RecordFilter, Rejection},
};

/// The number of times to retry starting the [`Discv5`] service, with exponential backoff.
const START_MAX_RETRIES: usize = 3;

/// The number of attempts to start the [`Discv5`] event stream before giving up.
const EVENT_STREAM_MAX_ATTEMPTS: u32 = 10;

/// The delay between attempts to start the [`Discv5`] event stream.
const EVENT_STREAM_RETRY_DELAY: Duration = Duration::from_secs(2);

/// The number of records the channel to gossip holds.
const ENR_CHANNEL_CAPACITY: usize = 1024;

/// How often the driver saves the bootstore, refreshes the sessions it holds and hands gossip
/// the peers it lost, by default, see [`Discv5Driver::store_interval`].
const STORE_INTERVAL: Duration = Duration::from_secs(60);

/// The most saved records that seed the discovery table at a time, see [`reseed`]: as many as
/// geth seeds from its node database (`seedCount`). Also how many peers discovery must hold
/// connected for the driver to stop seeding.
const SEED_COUNT: usize = 30;

/// How long ago gossip may have last reached a saved record for discovery to hand it over again
/// every store interval, see [`forward_saved`]: as long as op-node keeps a discovered address
/// (`discoveredAddrTTL`).
const REDIAL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a session keeps its saved record without evidence, see
/// [`BootStore::session_started`]: long enough for the session to last the five minutes that
/// confirm its record, or for gossip's dial to reach the node, and a store interval for the result
/// to be noted.
const SESSION_GRACE: Duration = Duration::from_secs(60 * 60);

/// How long the evidence for a saved record's address counts, see [`BootStore::expire`]: a week,
/// as long as op-node keeps the addresses of its static peers. Until then a peer gossip reached
/// ranks above the candidates: it is evicted last, and seeds first. geth seeds the nodes that
/// answered within five days, and a week lets a node stopped for a few days do the same.
const EVIDENCE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long discovery waits before it hands gossip a record again in answer to a
/// [`PeerRequest`], see [`pick_peers`]: as long as the store interval at which it handed gossip
/// the saved records before gossip asked for them.
const HANDED_OUT_COOLDOWN: Duration = Duration::from_secs(60);

// The redials go by the evidence that expiry keeps.
const _: () = assert!(REDIAL_MAX_AGE.as_secs() < EVIDENCE_TTL.as_secs());

/// How often the driver expires the bootstore's evidence, see [`Discv5Driver::expiry_interval`]:
/// as often as geth (`dbCleanupCycle`).
const EXPIRY_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// A record our own gossip should dial, see [`Discv5Driver::record_to_dial`].
#[derive(Debug, PartialEq, Eq)]
struct RecordToDial {
    /// The name of the discovery event that brought it, for metrics and logs.
    event: &'static str,
    /// The record.
    enr: Enr,
    /// The socket the session's packets came from. The bootstore checks it against the record's
    /// UDP address, which discv5 doesn't always do.
    socket: SocketAddr,
}

/// The [`Discv5Driver`] drives the discovery service.
///
/// Calling [`Discv5Driver::start`] spawns a new [`Discv5`]
/// discovery service in a new tokio task and returns a
/// [`Discv5Handler`].
///
/// Channels are used to communicate between the [`Discv5Handler`]
/// and the spawned task containing the [`Discv5`] service.
///
/// Since some requested operations are asynchronous, this pattern of message
/// passing is used as opposed to wrapping the [`Discv5`] in an `Arc<Mutex<>>`.
/// If an `Arc<Mutex<>>` were used, a lock held across the operation's future
/// would be needed since some asynchronous operations require a mutable
/// reference to the [`Discv5`] service.
#[derive(Debug)]
pub struct Discv5Driver {
    /// The [`Discv5`] discovery service.
    ///
    /// discv5 has one event stream, which the driver takes when it starts: a stream taken from
    /// here before then closes at that point.
    #[debug(skip)]
    pub disc: Discv5,
    /// The bootstore, which saves the bootnodes and the records a session confirmed, so that
    /// the node can dial them again after a restart.
    pub bootstore: BootStore,
    /// Bootnodes used to bootstrap the discovery service.
    pub bootnodes: BootNodes,
    /// The chain ID of the network.
    pub chain_id: u64,
    /// Which records the driver uses, see [`RecordFilter`]. Not public, as its table filter must
    /// stay the one discv5 was built with.
    pub(crate) filter: RecordFilter,
    /// The interval to discovery random nodes.
    pub interval: Duration,
    /// Whether to hand the saved records of the peers gossip reached lately to the enr receiver,
    /// at startup and then every `store_interval`, so that gossip redials the peers it lost, and
    /// to answer gossip's requests for peers, see [`PeerRequest`].
    pub forward: bool,
    /// The interval at which to store the ENRs in the bootstore, a minute by default.
    pub store_interval: Duration,
    /// The frequency at which to remove random nodes from the discovery table.
    /// This is not enabled (`None`) by default.
    pub remove_interval: Option<Duration>,
    /// How long after a session the driver expires the bootstore's old evidence,
    /// [`EXPIRY_INTERVAL`] by default.
    pub(crate) expiry_interval: Duration,
}

impl Discv5Driver {
    /// Returns a new [`Discv5Builder`] instance.
    pub fn builder(
        local_node: LocalNode,
        chain_id: u64,
        discovery_config: Config,
    ) -> Discv5Builder {
        Discv5Builder::new(local_node, chain_id, discovery_config)
    }

    /// Instantiates a new [`Discv5Driver`]. `table_filter` must be the one `disc` was built with,
    /// as the driver also drops the saved records it rejects. It uses only records whose address
    /// discovery contacts `allowed_subnets` allows. `disc` should
    /// be built with `report_discovered_peers` off, as [`Discv5Builder`] does: the driver doesn't
    /// use those reports, and they can push the events it does use out of discv5's event channel.
    pub fn new(
        disc: Discv5,
        table_filter: fn(&Enr) -> bool,
        allowed_subnets: AllowedSubnets,
        interval: Duration,
        chain_id: u64,
        bootstore: BootStore,
        bootnodes: BootNodes,
    ) -> Result<Self, std::io::Error> {
        let filter = RecordFilter::new(table_filter, allowed_subnets, disc.ip_mode());
        Ok(Self {
            disc,
            chain_id,
            filter,
            bootnodes,
            interval,
            forward: true,
            remove_interval: None,
            store_interval: STORE_INTERVAL,
            expiry_interval: EXPIRY_INTERVAL,
            bootstore,
        })
    }

    /// Starts the inner [`Discv5`] service.
    async fn init(self) -> Result<Self, discv5::Error> {
        let (s, res) = {
            |mut v: Self| async {
                let res = v.disc.start().await;
                (v, res)
            }
        }
            .retry(ExponentialBuilder::default().with_max_times(START_MAX_RETRIES))
            .context(self)
            .notify(|err: &discv5::Error, dur: Duration| {
                warn!(target: "discovery", ?err, "Failed to start discovery service [Duration: {:?}]", dur);
            })
            .await;
        res.map(|_| s)
    }

    /// Returns the peer a discovery event brings, if our own gossip should dial it: only a peer
    /// discovery has had a session with, and only if the address gossip dials from its record has
    /// the IP the session's packets came from, as only that address has shown that the node runs
    /// discovery. The driver then hands it to gossip, and saves its record in the bootstore, which
    /// dials the same address after a restart. Only a record valid for `chain_id` is dialed.
    ///
    /// A record that `filter` rejects is neither dialed nor saved. For one its table filter
    /// rejects, such as a private one on a node that uses only public addresses, the session is
    /// one the other node started, as our lookups and bootnodes go through the table filter.
    /// Refusing the dial doesn't keep the two apart: that node can dial us, and gossip accepts it.
    /// It leaves the dial to the node that saves the record. A node that dialed a record it doesn't
    /// save could never redial it, and its dial can come first, so that the other node holds only a
    /// connection it didn't dial, which doesn't confirm our record. Then neither node would redial
    /// once the connection drops.
    ///
    /// A record outside the allowed subnets may come from a session our lookup started, as lookups
    /// don't check the subnets. Gossip refuses that node in either direction, so no connection
    /// follows.
    ///
    /// The record comes from these events:
    ///
    /// - `SessionEstablished`: a session with the node started, in either direction. Our lookups
    ///   start one with each node they contact. discv5 only checked the record's UDP address of the
    ///   family the packets came in on, if it has one, not the TCP address gossip dials.
    ///
    ///   discv5 also adds such a node to its table without the table filter, and relays its record
    ///   to the nodes that look it up, who may not be able to reach it. discv5 has no hook to check
    ///   a record against the node asking for it, as geth does, so it is left to that node to
    ///   reject it.
    /// - `UnverifiableEnr`: a node started a session with us, but the record it presented doesn't
    ///   match the session: its UDP address isn't the one the packets came from, or it is another
    ///   node's record. discv5 keeps the session but leaves the node out of its table. The record
    ///   is dialed only if it is the session's node's, and its IP is the session's, as when a NAT
    ///   rewrites only the port the packets come from. Another node's record isn't: no session has
    ///   confirmed that node.
    ///
    /// A `Discovered` record, from another node's answer to one of our lookups, isn't dialed:
    /// discv5 sends it before any check, and nothing shows that the node is at the address in it.
    /// The lookup that found it contacts it, if the table filter lets it, and a session follows.
    /// [`Discv5Builder`] turns these reports off, so the driver warns if they arrive.
    fn record_to_dial(
        event: discv5::Event,
        chain_id: u64,
        filter: &RecordFilter,
    ) -> Option<RecordToDial> {
        let (kind, enr, socket) = match event {
            discv5::Event::Discovered(_) => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    warn!(target: "discovery", "discv5 reports discovered records, which the driver expects to be off: they can fill discv5's event channel and push out the session events that bring the peers to dial; turn off report_discovered_peers, as Discv5Builder does");
                });
                return None;
            }
            discv5::Event::SessionEstablished(enr, socket) => ("session_established", enr, socket),
            discv5::Event::UnverifiableEnr { enr, socket, node_id } => {
                if enr.node_id() != node_id {
                    debug!(target: "discovery", %socket, ?enr, "Ignoring another node's record, presented in a session");
                    return None;
                }
                ("unverifiable_enr", enr, socket)
            }
            _ => return None,
        };
        if EnrValidation::validate(&enr, chain_id).is_invalid() {
            return None;
        }
        if !holds_session_ip(&enr, socket.ip()) {
            debug!(target: "discovery", event = kind, %socket, "Ignoring a record without a TCP address at the IP its session came from");
            return None;
        }
        if let Err(rejection) = filter.check(&enr) {
            debug!(target: "discovery", event = kind, %socket, ?rejection, "Leaving the dial to a session whose record the filter rejects");
            return None;
        }
        Some(RecordToDial { event: kind, enr, socket })
    }

    /// Bootstraps the [`Discv5`] table with `bootnodes`, and adds those of our chain to `store`.
    /// Returns the records of those of our chain, for gossip to dial while it needs peers.
    async fn bootstrap_peers(
        store: &mut BootStore,
        bootnodes: BootNodes,
        chain_id: u64,
        filter: &RecordFilter,
        disc: &Discv5,
    ) -> Vec<Enr> {
        let initial_store_length = store.len();
        let mut ours = Vec::new();

        for bn in bootnodes.0 {
            let res = match bn {
                BootNode::Enr(enr) => Ok(enr),
                BootNode::Enode(enode) => {
                    match check_enode(filter, &enode) {
                        Ok(Ok(())) => {}
                        Ok(Err(rejection)) => {
                            log_rejected_bootnode(&enode, rejection);
                            continue;
                        }
                        Err(err) => {
                            warn!(target: "discovery::bootstrap", %enode, err, "Ignoring a boot node discovery can't contact");
                            continue;
                        }
                    }
                    disc.request_enr(enode).await
                }
            };

            let Ok(enr) = res else {
                debug!(target: "discovery::bootstrap", ?res, "Failed to add boot node ENR to discovery table");
                continue;
            };

            // A bootnode given by enode URL may be in the table already, from the session that
            // fetched its record, which skips the table filter: remove the ones not kept.
            if let Err(rejection) = filter.check(&enr) {
                log_rejected_bootnode(&enr, rejection);
                disc.remove_node(&enr.node_id());
                continue;
            }

            // Every bootnode is an entry point for lookups, which find the nodes of every chain, so
            // it goes into the table whatever its chain. One given by enode URL is there already,
            // from the session that fetched its record.
            if let Err(e) = disc.add_enr(enr.clone()) {
                debug!(target: "discovery::bootstrap", ?enr, "Failed to add boot node: {e}");
                continue;
            }

            // But only a peer of our chain is saved, and so dialed by gossip. OP Mainnet's built-in
            // enode bootnodes, for one, have no `opstack` key, and its built-in ENRs are of other
            // chains.
            let validation = EnrValidation::validate(&enr, chain_id);
            if validation.is_invalid() {
                trace!(target: "discovery::bootstrap", ?enr, %validation, "Not saving a boot node that isn't a peer of this chain");
                continue;
            }

            store.add_enr(enr.clone());
            ours.push(enr);
        }

        let new_store_len = store.len();

        debug!(target: "discovery::bootstrap",
            added=%(new_store_len - initial_store_length),
            total=%new_store_len,
            "Added new ENRs to discv5 bootstore"
        );
        ours
    }

    /// Spawns a new [`Discv5`] discovery service in a new tokio task.
    ///
    /// Returns a [`Discv5Handler`] to communicate with the spawned task, and a receiver of the
    /// records for gossip to dial: those of the peers discovery has a session with, at the address
    /// the session came from, the bootnodes of our chain, once at startup, and the saved records
    /// of the peers gossip reached lately, at startup and again every store interval, so that
    /// gossip redials the peers it lost. It doesn't yield the results of lookups. Gossip dials
    /// them only while it has fewer peers than its low tide, and drops the rest.
    ///
    /// The task is detached and stops when:
    /// - startup fails: [`Discv5`] does not start after `START_MAX_RETRIES` retries with
    ///   exponential backoff, or its event stream does not start after `EVENT_STREAM_MAX_ATTEMPTS`
    ///   attempts, `EVENT_STREAM_RETRY_DELAY` apart;
    /// - the [`Discv5`] event stream ends;
    /// - every [`Discv5Handler`] clone and the ENR receiver are dropped.
    ///
    /// Dropping only the handler, or only the ENR receiver, keeps it running for the other.
    ///
    /// Requests sent before the handler is dropped are answered, those sent during startup once it
    /// completes. If the task stops for another reason, pending requests are dropped, so their
    /// response receivers return an error. When the task stops, the ENR receiver returns `None`
    /// once drained.
    pub fn start(self) -> (Discv5Handler, tokio::sync::mpsc::Receiver<Enr>) {
        let enr = self.disc.local_enr();
        if enr.tcp4() == Some(0) || enr.tcp6() == Some(0) {
            warn!(
                target: "discovery",
                "The ENR advertises TCP port 0, which no peer can dial: set its TCP port with \
                 advertise_gossip_tcp_port before starting discovery"
            );
        }
        let (handler, enr_recv, _task) = self.spawn();
        (handler, enr_recv)
    }

    /// Sets the IPv4 `tcp` and IPv6 `tcp6` ports of the local ENR to the TCP port of
    /// `gossip_addr`, but only those that are unset, which [`LocalNode::tcp_port`] marks with 0.
    ///
    /// A port that is missing from the ENR is not added, and a port that is already set is kept,
    /// so calling this again with another address has no effect. The IP of `gossip_addr` is never
    /// used.
    ///
    /// Call it once gossip has bound its listen address, and before [`Self::start`], so that no
    /// peer sees a TCP port of 0.
    ///
    /// Fails if a port is unset and `gossip_addr` has no TCP port to set it to.
    pub fn advertise_gossip_tcp_port(
        &self,
        gossip_addr: &Multiaddr,
    ) -> Result<(), AdvertiseTcpPortError> {
        let enr = self.disc.local_enr();
        for (key, port) in [("tcp", enr.tcp4()), ("tcp6", enr.tcp6())] {
            if port != Some(0) {
                continue;
            }
            let gossip_port = gossip_addr
                .iter()
                .find_map(|p| match p {
                    Protocol::Tcp(port) => Some(port),
                    _ => None,
                })
                .ok_or_else(|| AdvertiseTcpPortError::NoGossipTcpPort(gossip_addr.clone()))?;
            self.disc
                .enr_insert(key, &gossip_port)
                .map_err(AdvertiseTcpPortError::EnrUpdateFailed)?;
        }
        Ok(())
    }

    /// Spawns a new [`Discv5`] discovery service in a new tokio task.
    ///
    /// Same as [`Discv5Driver::start`], but also returns the [`JoinHandle`] of the task.
    fn spawn(mut self) -> (Discv5Handler, tokio::sync::mpsc::Receiver<Enr>, JoinHandle<()>) {
        let chain_id = self.chain_id;
        let filter = self.filter.clone();
        let (req_sender, mut req_recv) = channel::<HandlerRequest>(1024);
        let (enr_sender, enr_recv) = channel::<Enr>(ENR_CHANNEL_CAPACITY);

        let task = spawn_in_current_span(async move {
            // When this run of the driver started. The bootstore's evidence from before then is
            // from an earlier run, and gossip doesn't redial the peers it shows, see
            // `forward_saved`.
            let driver_started_at = SystemTime::now();
            let remove = self.remove_interval.is_some();
            let remove_dur = self.remove_interval.unwrap_or(std::time::Duration::from_secs(600));
            let mut removal_interval = tokio::time::interval(remove_dur);
            let mut interval = tokio::time::interval(self.interval);
            // Its first tick is due at once, which the loop gets on its first poll, after startup:
            // it then seeds the table, saves the bootstore and hands gossip the peers it lost,
            // and does so again every store interval.
            let mut store_interval = tokio::time::interval(self.store_interval);

            // Step 1: Start the discovery service.
            let Ok(s) = self.init().await else {
                error!(target: "discovery", "Failed to start discovery service");
                return;
            };
            self = s;
            trace!(target: "discovery", "Discv5 Initialized");

            // Step 2: Start the event stream before any session starts: discv5 drops the events
            // it has no stream for, and a session is reported only when it starts.
            let mut attempt = 1;
            let mut event_stream = loop {
                match self.disc.event_stream().await {
                    Ok(event_stream) => {
                        break event_stream;
                    }
                    Err(e) if attempt < EVENT_STREAM_MAX_ATTEMPTS => {
                        warn!(target: "discovery", "Failed to start event stream: {:?}", e);
                        sleep(EVENT_STREAM_RETRY_DELAY).await;
                        attempt += 1;
                        info!(target: "discovery", "Retrying event stream startup... (Attempt {}/{})", attempt, EVENT_STREAM_MAX_ATTEMPTS);
                    }
                    Err(e) => {
                        error!(target: "discovery", "Failed to start event stream after {} attempts, aborting: {:?}", attempt, e);
                        return;
                    }
                }
            };

            // Step 3: Bootstrap the discovery table with bootnodes.
            let mut store = self.bootstore;
            // Evidence from before the restart, dated after it by a clock that ran ahead, would
            // count as reached since, see `forward_saved`.
            store.cap_evidence(driver_started_at);
            let bootnodes = self.bootnodes.or_built_in(chain_id);
            let bootnode_count = bootnodes.len();
            let ours =
                Self::bootstrap_peers(&mut store, bootnodes, chain_id, &filter, &self.disc).await;

            // Step 4: Remove the saved records the filter rejects: the bootstore may hold records
            // saved by an earlier version, which didn't check them, or while the filter allowed
            // more. The file changes at the next sync, once the driver has started.
            let removed = store.retain(|enr| filter.accepts(enr));
            if removed > 0 {
                debug!(target: "discovery", removed, "Removed saved records at addresses discovery doesn't use");
            }

            // The saved records seed the table at the first store interval, right after.
            let enrs = self.disc.table_entries_enr();
            info!(target: "discovery", "Discv5 started with {} ENRs from its bootnodes", enrs.len());
            // Without bootnodes, an empty start is expected, as for the first node of a new
            // network, which others bootstrap from.
            if enrs.is_empty() && store.is_empty() && bootnode_count > 0 {
                warn!(target: "discovery", bootnodes = bootnode_count, "Discovery has no node to start from: none of its bootnodes is in its table, and its bootstore is empty");
            }

            // Step 5: Hand gossip the bootnodes of our chain, once. Gossip dials them only while it
            // has fewer peers than its low tide, and drops the rest, so with more bootnodes than
            // that, some aren't dialed. It redials one only once it has reached it, and one that
            // doesn't answer discovery, as a bootnode that runs gossip only, gets no session that
            // would hand it over.
            if self.forward {
                forward_bootnodes(ours.clone(), &enr_sender);
            }

            // Step 6: Run the core driver loop.
            let mut handlers_dropped = false;
            // The node IDs of the saved records the driver seeded the table with last, see
            // `reseed`.
            let mut seeds = Vec::new();
            // When the bootstore's old evidence expires next: an interval after a session, and
            // only after a session since the last pass, so that expiry runs only while discovery
            // hears from the network. A node without network access, at startup or later, would
            // otherwise drop the records it can't refresh, and after a week all of them. The
            // interval gives the nodes that answer the time to refresh theirs, as after a restart
            // all the evidence may be older than it counts. geth starts expiring at the first
            // session, but then keeps going.
            let mut expire_at: Option<SystemTime> = None;
            // When the driver last handed gossip each record in answer to a request, see
            // `pick_peers`.
            let mut handed_out = HashMap::new();
            loop {
                tokio::select! {
                    msg = req_recv.recv(), if !handlers_dropped => {
                        // `recv` returns `None` once every handler is dropped and the requests
                        // sent before that are handled. Discovery keeps running for consumers
                        // of the ENR receiver.
                        let Some(msg) = msg else {
                            handlers_dropped = true;
                            continue;
                        };
                        match msg {
                            HandlerRequest::Metrics(tx) => {
                                let metrics = Discv5::metrics();
                                if let Err(e) = tx.send(metrics) {
                                    warn!(target: "discovery", "Failed to send metrics: {:?}", e);
                                }
                            }
                            HandlerRequest::PeerCount(tx) => {
                                let peers = self.disc.connected_peers();
                                if let Err(e) = tx.send(peers) {
                                    warn!(target: "discovery", "Failed to send peer count: {:?}", e);
                                }
                            }
                            HandlerRequest::LocalEnr(tx) => {
                                let enr = self.disc.local_enr().clone();
                                if let Err(e) = tx.send(enr.clone()) {
                                    warn!(target: "discovery", "Failed to send local enr: {:?}", e);
                                }
                            }
                            HandlerRequest::AddEnr(enr) => {
                                let _ = self.disc.add_enr(enr);
                            }
                            HandlerRequest::RequestEnr{out, addr} => {
                                let enr = self.disc.request_enr(addr).await;
                                if let Err(e) = out.send(enr) {
                                    warn!(target: "discovery", "Failed to send request enr: {:?}", e);
                                }
                            }
                            HandlerRequest::TableEnrs(tx) => {
                                let enrs = self.disc.table_entries_enr();
                                if let Err(e) = tx.send(enrs) {
                                    warn!(target: "discovery", "Failed to send table enrs: {:?}", e);
                                }
                            },
                            HandlerRequest::TableInfos(tx) => {
                                let infos = self.disc.table_entries();
                                if let Err(e) = tx.send(infos) {
                                    warn!(target: "discovery", "Failed to send table infos: {:?}", e);
                                }
                            },
                            HandlerRequest::BanPeers{peer_ids, ban_duration} => {
                                // By node ID, which the peer ID's key gives: the addresses a peer
                                // listens on needn't match the ones its ENR advertises.
                                for peer_id in peer_ids {
                                    let Some(node_id) = peer_id_to_node_id(&peer_id) else {
                                        warn!(target: "discovery", %peer_id, "Cannot ban a peer whose ID holds no secp256k1 key");
                                        continue;
                                    };
                                    self.disc.ban_node(&node_id, Some(ban_duration));
                                }
                            },
                            HandlerRequest::TcpVerified { node_id, addr } => {
                                store.set_tcp_verified(node_id, addr, SystemTime::now());
                            }
                            HandlerRequest::RequestPeers(mut request) => {
                                if !self.forward {
                                    continue;
                                }
                                let wanted = request.want;
                                // Nothing else sends meanwhile, so the records picked all fit.
                                request.want = wanted.min(enr_sender.capacity());
                                let picked = pick_peers(request, &store, chain_id, &ours, &mut handed_out, SystemTime::now(), driver_started_at);
                                if picked.len() < wanted {
                                    debug!(target: "discovery", wanted, picked = picked.len(), "Discovery holds fewer usable records than gossip asked for");
                                }
                                for enr in picked {
                                    // Only a closed channel refuses them.
                                    if enr_sender.try_send(enr).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    // Nobody is left to send requests or to receive ENRs.
                    _ = enr_sender.closed(), if handlers_dropped => {
                        debug!(target: "discovery", "Handler and ENR receiver dropped, stopping discovery");
                        return;
                    }
                    event = event_stream.recv() => {
                        let Some(event) = event else {
                            error!(target: "discovery", "Discv5 event stream ended, stopping discovery");
                            return;
                        };
                        let session = matches!(
                            event,
                            discv5::Event::SessionEstablished(..) | discv5::Event::UnverifiableEnr { .. }
                        );
                        if session && expire_at.is_none() {
                            expire_at = SystemTime::now().checked_add(self.expiry_interval);
                        }
                        if let Some(RecordToDial { event: kind, enr, socket }) =
                            Self::record_to_dial(event, chain_id, &filter)
                        {
                            debug!(target: "discovery", event = kind, ?enr, "Valid ENR, passing it to gossip to dial");
                            metrics::gauge!(crate::Metrics::DISCOVERY_EVENT, "type" => kind).increment(1);
                            store.add_enr(enr.clone());
                            store.session_started(enr.node_id(), socket, SystemTime::now(), SESSION_GRACE);
                            forward_session(enr, &enr_sender);
                        }
                    }
                    _ = interval.tick() => {
                        let id = NodeId::random();
                        trace!(target: "discovery", "Finding random node: {}", id);
                        metrics::gauge!(crate::Metrics::FIND_NODE_REQUEST, "find_node" => "find_node").increment(1);
                        let fut = self.disc.find_node(id);
                        // Its results aren't dialed: the lookup contacts them, and gossip dials
                        // those discovery gets a session with.
                        spawn_in_current_span(async move {
                            if let Err(err) = fut.await {
                                info!(target: "discovery", "Failed to find node: {:?}", err);
                            }
                        });
                    }
                    _ = store_interval.tick() => {
                        let start = std::time::Instant::now();
                        let now = SystemTime::now();
                        let table = self.disc.table_entries();
                        refresh_connected(&mut store, &table, now);
                        if expire_at.take_if(|at| *at <= now).is_some() {
                            let dropped = store.expire(now, EVIDENCE_TTL);
                            debug!(target: "discovery", dropped, "Expired the bootstore's old evidence");
                        }
                        reseed(&store, chain_id, &self.disc, &table, &mut seeds);
                        // Only what the driver added: the bootnodes, and the records a session
                        // confirmed. discv5's table also holds records from other nodes' answers
                        // to our lookups, which nothing confirmed, and the bootstore would dial
                        // them at the address in them after a restart.
                        let Some(saved) = sync_on_blocking_thread(&mut store).await else {
                            debug!(target: "discovery", "The runtime is shutting down, stopping discovery");
                            return;
                        };
                        match saved {
                            Ok(true) => {
                                let elapsed = start.elapsed();
                                debug!(target: "discovery", "Bootstore ENRs stored in {:?}", elapsed);
                                metrics::histogram!(crate::Metrics::ENR_STORE_TIME, "store_time" => "store_time").record(elapsed.as_secs_f64());
                            }
                            Ok(false) => {}
                            Err(e) => warn!(target: "discovery", "Failed to sync bootstore: {:?}", e),
                        }
                        if self.forward {
                            forward_saved(&store, chain_id, &enr_sender, now, driver_started_at);
                        }
                        metrics::gauge!(crate::Metrics::DISCOVERY_PEER_COUNT).set(self.disc.connected_peers() as f64);
                    }
                    // Only enabled when a removal interval is configured.
                    _ = removal_interval.tick(), if remove => {
                        let enrs = self.disc.table_entries_enr();
                        if enrs.len() > 20 {
                            let mut rng = rand::rng();
                            let index = rand::Rng::random_range(&mut rng, 0..enrs.len());
                            let enr = enrs[index].clone();
                            debug!(target: "removal", "Removing random ENR: {:?}", enr);
                            self.disc.remove_node(&enr.node_id());
                        }
                    }
                }
            }
        });

        (Discv5Handler::new(chain_id, req_sender), enr_recv, task)
    }
}

/// Spawns `future` on Tokio in the current span, so that its logs carry the span discovery was
/// started in, such as the one each test node runs in.
fn spawn_in_current_span<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future.in_current_span())
}

/// Spawns discv5's own tasks like [`spawn_in_current_span`]. discv5's default executor spawns them
/// outside any span.
#[derive(Clone, Debug)]
pub(crate) struct CurrentSpanExecutor;

impl discv5::Executor for CurrentSpanExecutor {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        spawn_in_current_span(future);
    }
}

/// Returns whether the TCP address gossip dials from `enr`, see [`kona_peers::enr_tcp_socket`], has
/// `session_ip`, the IP that a session with the node came from. Then the session has confirmed the
/// address gossip dials, which is also the one it dials after a restart, once the bootstore has
/// saved the record.
fn holds_session_ip(enr: &Enr, session_ip: IpAddr) -> bool {
    kona_peers::enr_tcp_socket(enr)
        .is_some_and(|socket| socket.ip().to_canonical() == session_ip.to_canonical())
}

/// Returns why `filter` rejects the address of `enode`, a bootnode's enode URL, if it does, so that
/// discovery contacts it only if not: it checks a record at that address and UDP port, signed with
/// a throwaway key.
///
/// Discovery asks an enode bootnode for its record, which starts a session, and discv5 keeps a
/// node it has a session with whatever its address, so the address is checked before contact. It
/// reads the address with the parse `Discv5::request_enr` does, so it judges the one discovery
/// would contact, and fails with that parse's error for an enode URL discovery can't contact, such
/// as one with a DNS name or without a UDP port.
fn check_enode(
    filter: &RecordFilter,
    enode: &Multiaddr,
) -> Result<Result<(), Rejection>, &'static str> {
    let contact = NodeContact::try_from_multiaddr(enode.clone())?;
    let socket = contact.socket_addr();
    let mut record = Enr::builder();
    match socket.ip() {
        IpAddr::V4(ip) => record.ip4(ip).udp4(socket.port()),
        IpAddr::V6(ip) => record.ip6(ip).udp6(socket.port()),
    };
    let record = record
        .build(&enr::CombinedKey::generate_secp256k1())
        .map_err(|_| "Failed to build a record at the enode's address")?;
    Ok(filter.check(&record))
}

/// Logs why a bootnode is ignored, as a warning: the operator may have meant to use it.
fn log_rejected_bootnode(bootnode: &dyn fmt::Debug, rejection: Rejection) {
    match rejection {
        Rejection::TableFilter => {
            warn!(target: "discovery::bootstrap", ?bootnode, "Ignoring a boot node that the table filter rejects");
        }
        Rejection::OutsideAllowedSubnets => {
            warn!(target: "discovery::bootstrap", ?bootnode, "Ignoring a boot node outside the allowed subnets");
        }
    }
}

/// Saves `store` on a blocking thread, and returns what [`BootStore::sync`] returned, or `None` if
/// the runtime is shutting down.
///
/// A save writes a file and syncs it to disk, which can take a while on a slow disk, so it runs
/// off the runtime's thread, which runs discv5's and gossip's tasks too. The caller waits for it,
/// so nothing changes the store meanwhile.
async fn sync_on_blocking_thread(store: &mut BootStore) -> Option<Result<bool, BootStoreError>> {
    let mut saving = std::mem::replace(store, BootStore::in_memory());
    let saved = tokio::task::spawn_blocking(move || {
        let result = saving.sync();
        (saving, result)
    })
    .await;
    match saved {
        Ok((saved, result)) => {
            *store = saved;
            Some(result)
        }
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => None,
    }
}

/// Returns how many saved records [`forward_saved`] may hand over now: the room left in the
/// channel to gossip beyond half of its capacity. That half stays free for the records of the
/// sessions that start before gossip catches up, which are handed over only once.
fn room_for_saved(sender: &mpsc::Sender<Enr>) -> usize {
    sender.capacity().saturating_sub(sender.max_capacity() / 2)
}

/// Notes in `store` that discovery's sessions with the nodes `table` holds as connected still
/// work: discv5 pings each of them at the UDP address in its record every five minutes, and holds
/// it as disconnected once a request to it fails. A session confirms its record's UDP address only
/// once it has lasted, see [`BootStore::set_udp_verified`], and this is how the store learns that
/// it has, and later that it still does: the session lasts as long as the pings answer, for days.
///
/// The evidence is for the UDP address in the table's record, which discv5 pings, so a stored
/// record gets it only if it holds that address. A node may have replaced its record since its
/// session started, and discv5 then holds the new one. Saving that would need the checks
/// [`Discv5Driver::record_to_dial`] makes of a session's record, against the address the session
/// came from, which the table doesn't have: the node's next session brings it. But if the new
/// record keeps the UDP address, the stored one's still works.
///
/// The table doesn't say either which address a session pings, so a record with both is checked
/// at its IPv4 address, and at its IPv6 address only if it has no IPv4 one. A session over IPv6
/// with a dual-stack node then confirms the IPv4 address in its record, which the node signed.
fn refresh_connected(store: &mut BootStore, table: &[(NodeId, Enr, NodeStatus)], at: SystemTime) {
    for (node_id, enr, status) in table {
        if !status.is_connected() {
            continue;
        }
        let socket =
            enr.udp4_socket().map(SocketAddr::V4).or_else(|| enr.udp6_socket().map(SocketAddr::V6));
        if let Some(socket) = socket {
            store.set_udp_verified(*node_id, socket, at);
        }
    }
}

/// Seeds `disc`'s table with saved records while discovery holds fewer than [`SEED_COUNT`] peers
/// connected in `table`, its entries: at startup, and then at each store interval, so that a node
/// whose seeds and bootnodes don't answer goes on to the other saved records, rather than finding
/// no peers although its bootstore names others that may answer. Once enough are connected, the
/// lookups find the rest.
///
/// A store interval is a dozen lookups, which contact each seed several times, so a seed that is
/// still disconnected then won't answer. Those of `seeds`, the node IDs of the last seeds, are
/// removed first, to make room for the next: discv5 adds a seed as disconnected, which it refuses
/// into a full bucket, and the farthest holds half of the node IDs. Only the driver's own seeds
/// are removed, not the bootnodes, the records lookups found, or the seeds that answered.
fn reseed(
    store: &BootStore,
    chain_id: u64,
    disc: &Discv5,
    table: &[(NodeId, Enr, NodeStatus)],
    seeds: &mut Vec<NodeId>,
) {
    let connected = table.iter().filter(|(_, _, status)| status.is_connected()).count();
    if connected >= SEED_COUNT {
        return;
    }
    for (node_id, _, status) in table {
        if !status.is_connected() && seeds.contains(node_id) {
            disc.remove_node(node_id);
        }
    }
    *seeds = seed_table(store, chain_id, disc);
}

/// Adds up to [`SEED_COUNT`] of the saved records of peers of the chain `chain_id` to `disc`'s
/// table, in [`seed_order`], and returns their node IDs. Discovery's lookups then contact them,
/// and the sessions that start hand them to gossip.
///
/// Skips the records already in the table, the bootnodes, and those without a UDP address that
/// discovery can contact, which discv5 refuses with a WARN. Counts only the records the table
/// takes: a full bucket refuses the rest.
fn seed_table(store: &BootStore, chain_id: u64, disc: &Discv5) -> Vec<NodeId> {
    let ip_mode = disc.ip_mode();
    let mut seeded = Vec::new();
    for enr in seed_order(store, chain_id) {
        if seeded.len() == SEED_COUNT {
            break;
        }
        if ip_mode.get_contactable_addr(enr).is_none() || disc.find_enr(&enr.node_id()).is_some() {
            continue;
        }
        match disc.add_enr(enr.clone()) {
            Ok(()) => seeded.push(enr.node_id()),
            Err(err) => {
                trace!(target: "discovery", %enr, err, "The table didn't take a saved record")
            }
        }
    }
    debug!(target: "discovery", seeded = seeded.len(), "Seeded the discovery table with saved records");
    seeded
}

/// Returns the saved records of peers of the chain `chain_id` in the order they seed the table:
/// those gossip reached first, and then the candidates, which only sessions confirmed. Anyone can
/// start sessions, under fresh keys, so these alone shouldn't take the seeds of the peers gossip
/// reached. Expiry keeps the first tier to the peers it reached within [`EVIDENCE_TTL`].
///
/// Each tier is in a random order, drawn afresh each time, not the most recently confirmed first,
/// as geth seeds random nodes from its node database. A connection keeps its record's evidence
/// fresh, so the most recent records are the peers the node was connected to when it stopped: if
/// those were all an attacker's, seeding them first would eclipse the node again.
fn seed_order(store: &BootStore, chain_id: u64) -> Vec<&Enr> {
    let mut entries: Vec<_> = store.valid_peers_with_chain_id(chain_id).collect();
    entries.shuffle(&mut rand::rng());
    // A stable sort, so each tier keeps the shuffled order.
    entries.sort_by_key(|entry| entry.tcp_verified_at().is_none());
    entries.into_iter().map(|entry| entry.enr()).collect()
}

/// Hands gossip the saved records of the peers it reached since `driver_started_at`, when this run
/// of the driver started, and within [`REDIAL_MAX_AGE`] of `now`, so that it redials the peers it
/// lost. Gossip dials those it isn't connected to, while it needs peers. It redials a peer only
/// when discovery hands it over again, and discovery reports a session only when it starts, which
/// discv5 keeps going for as long as it pings the node.
///
/// Not the candidates, which only sessions confirmed: anyone can start sessions under fresh keys,
/// and gossip would redial a flood's candidates at every store interval. A candidate is dialed
/// when its session starts, if gossip needs peers then. Nor the peers gossip lost longer ago: a
/// connection keeps its record's evidence fresh, so a lost peer's evidence dates from about when
/// gossip lost it, and redialing it every minute after that long only fails. Nor the peers it
/// reached before the driver started: those are the peers the node was connected to when it
/// stopped, and if they were all an attacker's, redialing them would eclipse it again. After a
/// restart, the saved records seed the table instead, at random, see [`seed_order`]. Evidence from
/// before the restart that a clock which ran ahead dated after it is dated `driver_started_at`
/// when the driver starts, so that it doesn't count, see [`BootStore::cap_evidence`].
///
/// Every record gossip reached has a TCP address, the one it reached: the store confirms only a
/// record's own address, and a newer record keeps that evidence only if its TCP address is the
/// same.
///
/// Doesn't wait for room in the channel, which would pile up tasks waiting to send: it hands over
/// only as many as [`room_for_saved`] allows, and the rest at a later store interval. They are
/// handed over in a random order, so that each interval gets a different part of them through.
fn forward_saved(
    store: &BootStore,
    chain_id: u64,
    sender: &mpsc::Sender<Enr>,
    now: SystemTime,
    driver_started_at: SystemTime,
) {
    let cutoff = now
        .checked_sub(REDIAL_MAX_AGE)
        .map_or(driver_started_at, |cutoff| cutoff.max(driver_started_at));
    let mut enrs: Vec<_> = store
        .valid_peers_with_chain_id(chain_id)
        .filter(|entry| entry.tcp_verified_at().is_some_and(|at| at > cutoff))
        .map(BootStoreEntry::enr)
        .collect();
    enrs.shuffle(&mut rand::rng());
    let room = room_for_saved(sender);
    if enrs.len() > room {
        debug!(target: "discovery", saved = enrs.len(), room, "Handing over part of the saved records, keeping room in the channel to gossip for session records");
        enrs.truncate(room);
    }
    for enr in enrs {
        // Nothing else sends meanwhile, so they all fit, and only a closed channel refuses them.
        if sender.try_send(enr.clone()).is_err() {
            return;
        }
    }
}

/// Returns the records to hand gossip in answer to `request`: up to `request.want` of them, of
/// peers of the chain `chain_id`, in this order, each tier the most recent first:
///
/// 1. The saved records of the peers gossip reached since `driver_started_at`, when this run of the
///    driver started, and within [`REDIAL_MAX_AGE`] of `now`, see [`forward_saved`] for why only
///    those.
/// 2. The saved records of the nodes discovery has had a session with since then, from the
///    session's UDP address. Anyone can start sessions under fresh keys, so these come after the
///    peers gossip reached.
/// 3. The `bootnodes` of our chain, for one that doesn't answer discovery, as a bootnode that runs
///    gossip only, which no session would bring.
///
/// Leaves out the records without a TCP address, which gossip couldn't dial, and those it handed
/// out within [`HANDED_OUT_COOLDOWN`] before `now`, which `handed_out` holds. Then it asks
/// `request`'s `would_dial` about each of the rest, see [`PeerRequest::new`]. The records it picks
/// are added to `handed_out`. Gossip asks every few seconds while it needs peers, and the cooldown
/// keeps it from dialing a peer that doesn't answer each time, without remembering its failed
/// dials.
///
/// The saved candidates from before `driver_started_at`, without a session since, aren't handed
/// out: they seed the table at random instead, see [`seed_order`], and a session with one brings
/// it.
fn pick_peers(
    request: PeerRequest,
    store: &BootStore,
    chain_id: u64,
    bootnodes: &[Enr],
    handed_out: &mut HashMap<NodeId, SystemTime>,
    now: SystemTime,
    driver_started_at: SystemTime,
) -> Vec<Enr> {
    let PeerRequest { want, mut would_dial } = request;
    handed_out.retain(|_, at| at.checked_add(HANDED_OUT_COOLDOWN).is_some_and(|until| until > now));
    let cutoff = now
        .checked_sub(REDIAL_MAX_AGE)
        .map_or(driver_started_at, |cutoff| cutoff.max(driver_started_at));
    let mut reached = Vec::new();
    let mut sessions = Vec::new();
    for entry in store.valid_peers_with_chain_id(chain_id) {
        if let Some(at) = entry.tcp_verified_at().filter(|at| *at > cutoff) {
            reached.push((at, entry.enr()));
        } else if let Some(at) = entry.session_started_at() {
            sessions.push((at, entry.enr()));
        }
    }
    reached.sort_by_key(|&(at, _)| Reverse(at));
    sessions.sort_by_key(|&(at, _)| Reverse(at));
    let candidates =
        reached.into_iter().chain(sessions).map(|(_, enr)| enr).chain(bootnodes.iter());

    let mut picked = Vec::new();
    for enr in candidates {
        if picked.len() >= want {
            break;
        }
        // Also leaves out a bootnode picked from the saved records.
        if handed_out.contains_key(&enr.node_id()) {
            continue;
        }
        let (Some(peer_id), Some(socket)) = (enr_to_peer_id(enr), kona_peers::enr_tcp_socket(enr))
        else {
            continue;
        };
        if !would_dial(peer_id, CanonicalIp::from(socket.ip())) {
            continue;
        }
        handed_out.insert(enr.node_id(), now);
        picked.push(enr.clone());
    }
    picked
}

/// Hands gossip the records of the bootnodes, those with a TCP address, which gossip dials while it
/// needs peers. The channel is empty at startup, so only a closed one refuses them.
fn forward_bootnodes(bootnodes: Vec<Enr>, sender: &mpsc::Sender<Enr>) {
    for enr in bootnodes.into_iter().filter(|enr| kona_peers::enr_tcp_socket(enr).is_some()) {
        if sender.try_send(enr).is_err() {
            return;
        }
    }
}

/// Hands gossip the record of a node that discovery has just had a session with, for gossip to
/// dial while it needs peers.
///
/// Doesn't wait for room in the channel: nodes that start sessions with us decide how many arrive,
/// and tasks waiting to send them would pile up. A dropped record is handed over again when the
/// node's session starts again, or with the saved records if the bootstore saved it.
fn forward_session(enr: Enr, sender: &mpsc::Sender<Enr>) {
    match sender.try_send(enr) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            debug!(target: "discovery", "The channel to gossip is full, dropping a session's record");
            metrics::counter!(crate::Metrics::DROPPED_ENRS).increment(1);
        }
        Err(TrySendError::Closed(_)) => {
            debug!(target: "discovery", "The channel to gossip is closed, dropping a session's record");
        }
    }
}

#[cfg(test)]
mod tests;
