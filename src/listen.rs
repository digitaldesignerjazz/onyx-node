//! `onyx-node listen` — live nxmesh listener + counter-pulse loop.
//!
//! Wire-compatible with `nxmesh::NxMeshNode`: libp2p gossipsub (signed,
//! strict validation, same message-id function) over TCP+Noise+Yamux and
//! QUIC, identify protocol `/nexus/nxmesh/0.1.0`, payloads are
//! `nxmesh::MeshMessage` JSON. A local swarm is built here because
//! `NxMeshNode::run(self)` consumes the node and so cannot publish while
//! its event loop is running.
//!
//! Incoming `AgentHeartbeat` (and other non-`Gossip`) messages are written to
//! `<status>/peers/<node_id|peer_id>.json` (latest) and appended to
//! `<status>/peers/pulses.log`. Incoming `MeshMessage::Gossip` is appended to
//! `<status>/messages.log` and does not touch the peer records. Every interval
//! a counter-pulse (`Pulse::alive`) is published, `<status>/last_pulse.json`
//! is refreshed and a line is appended to `<status>/counter_pulses.log`.
//! The listen loop also drains `<status>/outbox/*.json` (written by
//! `onyx-node say`) and publishes each as `MeshMessage::Gossip`.

use crate::identity::NodeIdentity;
use crate::pulse::Pulse;
use crate::runtime::RuntimeState;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use libp2p::swarm::behaviour::toggle::Toggle;
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{gossipsub, identify, mdns, noise, ping, tcp, yamux, Multiaddr, PeerId};
use crate::mesh_proto::{load_or_generate_key, MeshMessage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{info, warn};

/// Maximum UTF-8 byte length of a free-text gossip message.
pub const MAX_GOSSIP_BYTES: usize = 512;
/// How often the listen loop drains the outbox.
const OUTBOX_POLL_MS: u64 = 250;
/// Non-transient publish failures are retried this many times, then moved aside.
const MAX_PUBLISH_ATTEMPTS: u32 = 8;

pub const DEFAULT_LISTEN_ADDRS: &str = "/ip4/0.0.0.0/tcp/4710,/ip4/0.0.0.0/udp/4710/quic-v1";

#[derive(Debug, Clone)]
pub struct ListenConfig {
    pub topic: String,
    pub interval_secs: u64,
    pub peers: Vec<String>,
    pub listen_addrs: Vec<String>,
    pub status_dir: PathBuf,
    pub mesh_key: PathBuf,
    pub enable_mdns: bool,
    /// Marks this node's counter-pulses as a local loopback test peer.
    pub test_peer: bool,
}

#[derive(NetworkBehaviour)]
struct OnyxBehaviour {
    gossipsub: gossipsub::Behaviour,
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    mdns: Toggle<mdns::tokio::Behaviour>,
}

/// Split a comma / newline list and drop comments and blanks.
pub fn parse_peer_list(raw: &str) -> Vec<String> {
    raw.split(|c| c == ',' || c == '\n')
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Read peer multiaddrs from a file (one per line, `#` comments) if it exists.
pub fn read_peer_file(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|s| parse_peer_list(&s))
        .unwrap_or_default()
}

/// Safe filename for a peer record.
pub fn peer_file_name(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() { "unknown".into() } else { format!("{trimmed}.json") }
}

fn append_line(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{}", serde_json::to_string(value)?)?;
    Ok(())
}

fn heartbeat_from(pulse: &Pulse) -> MeshMessage {
    MeshMessage::AgentHeartbeat {
        agent: pulse.agent.clone(),
        node_id: pulse.node_id.clone(),
        status: pulse.status.clone(),
        ts: pulse.ts,
        extra: pulse.extra.clone(),
    }
}

/// One queued outbound free-text message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxMessage {
    pub from: String,
    pub text: String,
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub attempts: u32,
}

/// Result of routing one received gossipsub payload.
#[derive(Debug)]
pub enum IncomingRecord {
    /// Heartbeat / other mesh message written under `peers/`.
    Pulse { path: PathBuf, record: Value },
    /// Free-text `Gossip` appended to `messages.log`.
    Message { record: Value },
}

/// Trim and reject empty or oversized free-text messages.
pub fn validate_gossip_text(text: &str) -> Result<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("message text is empty (whitespace-only messages are rejected)");
    }
    if trimmed.len() > MAX_GOSSIP_BYTES {
        bail!(
            "message text is {} UTF-8 bytes; max is {MAX_GOSSIP_BYTES}",
            trimmed.len()
        );
    }
    Ok(trimmed.to_string())
}

fn outbox_dir(status_dir: &Path) -> PathBuf {
    status_dir.join("outbox")
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Enqueue a validated gossip message for the running listener.
/// Writes `<status>/outbox/<id>.json` via write-then-rename.
pub fn enqueue_outbox(status_dir: &Path, from: &str, text: &str) -> Result<PathBuf> {
    let text = validate_gossip_text(text)?;
    let dir = outbox_dir(status_dir);
    fs::create_dir_all(&dir)?;
    let nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let name = format!("{nanos}-{:016x}.json", rand::random::<u64>());
    let path = dir.join(name);
    let msg = OutboxMessage {
        from: from.to_string(),
        text,
        ts: Utc::now(),
        attempts: 0,
    };
    atomic_write(&path, &serde_json::to_vec_pretty(&msg)?)?;
    Ok(path)
}

/// Ready outbox files (`*.json`, not in-progress `.tmp` writes), oldest first.
pub fn list_outbox(status_dir: &Path) -> Result<Vec<PathBuf>> {
    let dir = outbox_dir(status_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|s| s.to_str()) == Some("json")
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.ends_with(".json") && !n.ends_with(".json.tmp"))
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    Ok(files)
}

fn move_outbox_aside(status_dir: &Path, path: &Path, reason: &str) {
    let failed = outbox_dir(status_dir).join("failed");
    if let Err(e) = fs::create_dir_all(&failed) {
        warn!("create outbox/failed: {e}");
        return;
    }
    let dest = failed.join(path.file_name().unwrap_or_default());
    if let Err(e) = fs::rename(path, &dest) {
        warn!("move failed outbox {} -> {}: {e}", path.display(), dest.display());
    } else {
        warn!("outbox {} moved to failed: {reason}", path.display());
    }
}

/// Append one incoming `Gossip` to `<status>/messages.log`.
pub fn record_gossip(
    status_dir: &Path,
    from: &str,
    text: &str,
    ts: DateTime<Utc>,
    source: Option<String>,
    via: String,
    topic: &str,
) -> Result<Value> {
    let record = json!({
        "received_at": Utc::now().to_rfc3339(),
        "topic": topic,
        "from_peer": source,
        "via_peer": via,
        "from": from,
        "text": text,
        "ts": ts.to_rfc3339(),
    });
    fs::create_dir_all(status_dir)?;
    append_line(&status_dir.join("messages.log"), &record)?;
    info!(
        from,
        from_peer = record["from_peer"].as_str().unwrap_or("?"),
        via_peer = record["via_peer"].as_str().unwrap_or("?"),
        topic,
        bytes = text.len(),
        "gossip message received"
    );
    Ok(record)
}

/// Route one received payload: `Gossip` to `messages.log`, everything else
/// through [`record_incoming`].
pub fn handle_incoming(
    status_dir: &Path,
    data: &[u8],
    source: Option<String>,
    via: String,
    topic: &str,
) -> Result<IncomingRecord> {
    if let Ok(MeshMessage::Gossip { from, text, ts }) = serde_json::from_slice::<MeshMessage>(data) {
        let record = record_gossip(status_dir, &from, &text, ts, source, via, topic)?;
        return Ok(IncomingRecord::Message { record });
    }
    let (path, record) = record_incoming(status_dir, data, source, via, topic)?;
    Ok(IncomingRecord::Pulse { path, record })
}

/// Record one received heartbeat / other mesh message. Returns the peer file written.
pub fn record_incoming(
    status_dir: &Path,
    data: &[u8],
    source: Option<String>,
    via: String,
    topic: &str,
) -> Result<(PathBuf, Value)> {
    let received_at = chrono::Utc::now();
    let (message_type, key, message) = match serde_json::from_slice::<MeshMessage>(data) {
        Ok(MeshMessage::Gossip { .. }) => {
            bail!("Gossip messages are recorded via handle_incoming, not peers/");
        }
        Ok(msg) => {
            let v = serde_json::to_value(&msg)?;
            let ty = v["type"].as_str().unwrap_or("unknown").to_string();
            let key = match &msg {
                MeshMessage::AgentHeartbeat { node_id, .. } => node_id.clone(),
                _ => source.clone().unwrap_or_else(|| via.clone()),
            };
            (ty, key, v)
        }
        Err(_) => (
            "unparsed".to_string(),
            source.clone().unwrap_or_else(|| via.clone()),
            json!({ "raw": String::from_utf8_lossy(data) }),
        ),
    };
    let record = json!({
        "received_at": received_at.to_rfc3339(),
        "topic": topic,
        "from_peer": source,
        "via_peer": via,
        "message_type": message_type,
        "message": message,
    });
    let peers_dir = status_dir.join("peers");
    fs::create_dir_all(&peers_dir)?;
    let path = peers_dir.join(peer_file_name(&key));
    fs::write(&path, serde_json::to_string_pretty(&record)?)?;
    append_line(&peers_dir.join("pulses.log"), &record)?;
    Ok((path, record))
}

fn drain_outbox(
    swarm: &mut libp2p::Swarm<OnyxBehaviour>,
    topic: &gossipsub::IdentTopic,
    status_dir: &Path,
) {
    let files = match list_outbox(status_dir) {
        Ok(f) => f,
        Err(e) => {
            warn!("list outbox: {e}");
            return;
        }
    };
    for path in files {
        let raw = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                warn!("read outbox {}: {e}", path.display());
                continue;
            }
        };
        let mut queued: OutboxMessage = match serde_json::from_slice(&raw) {
            Ok(m) => m,
            Err(e) => {
                move_outbox_aside(status_dir, &path, &format!("unreadable JSON: {e}"));
                continue;
            }
        };
        let text = match validate_gossip_text(&queued.text) {
            Ok(t) => t,
            Err(e) => {
                move_outbox_aside(status_dir, &path, &e.to_string());
                continue;
            }
        };
        let envelope = MeshMessage::Gossip {
            from: queued.from.clone(),
            text,
            ts: queued.ts,
        };
        let data = match serde_json::to_vec(&envelope) {
            Ok(d) => d,
            Err(e) => {
                warn!("serialize gossip: {e}");
                continue;
            }
        };
        match swarm.behaviour_mut().gossipsub.publish(topic.clone(), data) {
            Ok(_) | Err(gossipsub::PublishError::Duplicate) => {
                if let Err(e) = fs::remove_file(&path) {
                    warn!("remove published outbox {}: {e}", path.display());
                } else {
                    info!(
                        from = queued.from.as_str(),
                        bytes = queued.text.len(),
                        "published gossip from outbox"
                    );
                }
            }
            Err(gossipsub::PublishError::InsufficientPeers) => {
                // Transient: no subscribed peers yet. Leave the file for the next drain.
                warn!(
                    file = %path.display(),
                    "gossip publish deferred: InsufficientPeers (will retry)"
                );
            }
            Err(e) => {
                queued.attempts = queued.attempts.saturating_add(1);
                if queued.attempts >= MAX_PUBLISH_ATTEMPTS {
                    move_outbox_aside(
                        status_dir,
                        &path,
                        &format!("publish failed after {} attempts: {e:?}", queued.attempts),
                    );
                } else {
                    warn!(
                        file = %path.display(),
                        attempt = queued.attempts,
                        "gossip publish failed: {e:?} (will retry)"
                    );
                    if let Err(w) = atomic_write(&path, &serde_json::to_vec_pretty(&queued).unwrap_or(raw)) {
                        warn!("rewrite outbox {}: {w}", path.display());
                    }
                }
            }
        }
    }
}

/// Run the listener forever.
pub async fn run(cfg: ListenConfig, id: NodeIdentity, rt: RuntimeState) -> Result<()> {
    let keypair = load_or_generate_key(&cfg.mesh_key)
        .with_context(|| format!("mesh key {}", cfg.mesh_key.display()))?;
    let local_peer = PeerId::from(keypair.public());
    fs::create_dir_all(cfg.status_dir.join("peers"))?;
    fs::create_dir_all(cfg.status_dir.join("outbox"))?;

    let message_id_fn = |m: &gossipsub::Message| {
        let mut s = DefaultHasher::new();
        m.data.hash(&mut s);
        gossipsub::MessageId::from(s.finish().to_string())
    };
    let gs_cfg = gossipsub::ConfigBuilder::default()
        .heartbeat_interval(Duration::from_secs(10))
        .validation_mode(gossipsub::ValidationMode::Strict)
        .message_id_fn(message_id_fn)
        .build()
        .map_err(|e| anyhow::anyhow!("gossipsub config: {e}"))?;
    let mut gossipsub = gossipsub::Behaviour::new(
        gossipsub::MessageAuthenticity::Signed(keypair.clone()),
        gs_cfg,
    )
    .map_err(|e| anyhow::anyhow!("gossipsub: {e}"))?;
    let topic = gossipsub::IdentTopic::new(cfg.topic.clone());
    gossipsub.subscribe(&topic)?;

    let mdns = if cfg.enable_mdns {
        match mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer) {
            Ok(m) => Some(m),
            Err(e) => {
                warn!("mDNS disabled: {e}");
                None
            }
        }
    } else {
        None
    };

    let behaviour = OnyxBehaviour {
        gossipsub,
        identify: identify::Behaviour::new(identify::Config::new(
            "/nexus/nxmesh/0.1.0".into(),
            keypair.public(),
        )),
        ping: ping::Behaviour::new(ping::Config::new()),
        mdns: Toggle::from(mdns),
    };

    let mut swarm = libp2p::SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)?
        .with_quic()
        .with_dns()?
        .with_behaviour(|_| behaviour)?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();

    for a in &cfg.listen_addrs {
        let addr: Multiaddr = a.parse().with_context(|| format!("listen addr {a}"))?;
        swarm.listen_on(addr)?;
    }

    let mut peer_addrs: Vec<Multiaddr> = Vec::new();
    for p in &cfg.peers {
        match p.parse::<Multiaddr>() {
            Ok(a) => peer_addrs.push(a),
            Err(e) => warn!("ignoring bad peer multiaddr {p}: {e}"),
        }
    }
    // dialed address -> connected peer
    let mut dialed: HashMap<Multiaddr, PeerId> = HashMap::new();
    for a in &peer_addrs {
        info!("dialing configured peer {a}");
        if let Err(e) = swarm.dial(a.clone()) {
            warn!("dial {a}: {e}");
        }
    }

    println!(
        "[listen] node_id={} peer_id={} topic={} interval={}s peers={:?} mdns={} test_peer={}",
        id.node_id, local_peer, cfg.topic, cfg.interval_secs, cfg.peers, cfg.enable_mdns, cfg.test_peer
    );
    if cfg.peers.is_empty() {
        println!("[listen] no configured peers — waiting for inbound dials / mDNS");
    }

    let period = Duration::from_secs(cfg.interval_secs.max(1));
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    let mut outbox_tick = tokio::time::interval(Duration::from_millis(OUTBOX_POLL_MS));
    outbox_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut round: u64 = 0;
    let mut listen_addrs: Vec<String> = Vec::new();

    loop {
        tokio::select! {
            ev = swarm.select_next_some() => match ev {
                SwarmEvent::NewListenAddr { address, .. } => {
                    println!("[listen] listening on {address}/p2p/{local_peer}");
                    listen_addrs.push(address.to_string());
                }
                SwarmEvent::ConnectionEstablished { peer_id, endpoint, num_established, .. } => {
                    if endpoint.is_dialer() {
                        let remote = endpoint.get_remote_address().clone();
                        for a in &peer_addrs {
                            if *a == remote || a.iter().zip(remote.iter()).all(|(x, y)| x == y) {
                                dialed.insert(a.clone(), peer_id);
                            }
                        }
                    }
                    println!("[listen] connected {peer_id} via {} (conns={num_established})", endpoint.get_remote_address());
                }
                SwarmEvent::ConnectionClosed { peer_id, num_established, cause, .. } => {
                    if num_established == 0 {
                        dialed.retain(|_, p| *p != peer_id);
                    }
                    println!("[listen] disconnected {peer_id} (remaining={num_established}) cause={cause:?}");
                }
                SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                    println!("[listen] outgoing connection error peer={peer_id:?}: {error}");
                }
                SwarmEvent::IncomingConnectionError { send_back_addr, error, .. } => {
                    println!("[listen] incoming connection error from {send_back_addr}: {error}");
                }
                SwarmEvent::Behaviour(OnyxBehaviourEvent::Mdns(mdns::Event::Discovered(list))) => {
                    for (peer, addr) in list {
                        println!("[listen] mDNS discovered {peer} at {addr}");
                        let _ = swarm.dial(addr);
                    }
                }
                SwarmEvent::Behaviour(OnyxBehaviourEvent::Gossipsub(gossipsub::Event::Subscribed { peer_id, topic })) => {
                    println!("[listen] peer {peer_id} subscribed to {topic}");
                }
                SwarmEvent::Behaviour(OnyxBehaviourEvent::Gossipsub(gossipsub::Event::Message {
                    propagation_source, message, ..
                })) => {
                    let src = message.source.map(|p| p.to_string());
                    match handle_incoming(&cfg.status_dir, &message.data, src, propagation_source.to_string(), message.topic.as_str()) {
                        Ok(IncomingRecord::Pulse { path, record: rec }) => println!(
                            "[pulse-in] {} type={} from={} node_id={} ts={} -> {}",
                            rec["received_at"].as_str().unwrap_or(""),
                            rec["message_type"].as_str().unwrap_or(""),
                            rec["from_peer"].as_str().unwrap_or("?"),
                            rec["message"]["payload"]["node_id"].as_str().unwrap_or("-"),
                            rec["message"]["payload"]["ts"].as_str().unwrap_or("-"),
                            path.display()
                        ),
                        Ok(IncomingRecord::Message { record: rec }) => println!(
                            "[msg-in] {} from={} text={}",
                            rec["received_at"].as_str().unwrap_or(""),
                            rec["from"].as_str().unwrap_or("?"),
                            rec["text"].as_str().unwrap_or("")
                        ),
                        Err(e) => warn!("failed to record incoming message: {e}"),
                    }
                }
                _ => {}
            },
            _ = outbox_tick.tick() => {
                drain_outbox(&mut swarm, &topic, &cfg.status_dir);
            }
            _ = tick.tick() => {
                round += 1;
                // re-dial configured peers that are not connected
                for a in &peer_addrs {
                    let up = dialed.get(a).map(|p| swarm.is_connected(p)).unwrap_or(false);
                    if !up {
                        let _ = swarm.dial(a.clone());
                    }
                }
                let mut pulse = Pulse::alive(&id, &cfg.topic, Some(&rt));
                if let Some(Value::Object(extra)) = pulse.extra.as_mut() {
                    extra.insert("round".into(), json!(round));
                    extra.insert("peer_id".into(), json!(local_peer.to_string()));
                    extra.insert("mesh_transport".into(), json!("nxmesh gossipsub (tcp+noise+yamux, quic-v1)"));
                    extra.insert("kind".into(), json!("counter-pulse"));
                    if cfg.test_peer {
                        extra.insert("test_peer".into(), json!("local loopback test peer — not a real mesh peer"));
                    }
                }
                if let Err(e) = pulse.write_status(&cfg.status_dir) {
                    warn!("write last_pulse.json: {e}");
                }
                let connected = swarm.connected_peers().count();
                let topic_peers = swarm.behaviour().gossipsub.all_peers()
                    .filter(|(_, t)| t.iter().any(|h| **h == topic.hash())).count();
                let data = serde_json::to_vec(&heartbeat_from(&pulse))?;
                let result = swarm.behaviour_mut().gossipsub.publish(topic.clone(), data);
                let (published, error) = match &result {
                    Ok(_) => (true, None),
                    Err(e) => (false, Some(format!("{e:?}"))),
                };
                let line = json!({
                    "round": round,
                    "ts": pulse.ts.to_rfc3339(),
                    "node_id": id.node_id,
                    "peer_id": local_peer.to_string(),
                    "topic": cfg.topic,
                    "published": published,
                    "error": error,
                    "connected_peers": connected,
                    "topic_peers": topic_peers,
                    "test_peer": cfg.test_peer,
                });
                if let Err(e) = append_line(&cfg.status_dir.join("counter_pulses.log"), &line) {
                    warn!("append counter_pulses.log: {e}");
                }
                let state = json!({
                    "node_id": id.node_id,
                    "peer_id": local_peer.to_string(),
                    "topic": cfg.topic,
                    "listen_addrs": listen_addrs,
                    "configured_peers": cfg.peers,
                    "connected_peers": swarm.connected_peers().map(|p| p.to_string()).collect::<Vec<_>>(),
                    "last_round": round,
                    "updated_at": chrono::Utc::now().to_rfc3339(),
                });
                let _ = fs::write(cfg.status_dir.join("listen_state.json"), serde_json::to_string_pretty(&state)?);
                println!(
                    "[pulse-out] round={round} ts={} published={published} connected={connected} topic_peers={topic_peers}{}",
                    pulse.ts.to_rfc3339(),
                    error.map(|e| format!(" error={e}")).unwrap_or_default()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_list_parsing() {
        let v = parse_peer_list("/ip4/1.2.3.4/tcp/1, /ip4/5.6.7.8/tcp/2\n# c\n\n/dns4/x/tcp/3 # tail");
        assert_eq!(v, vec!["/ip4/1.2.3.4/tcp/1", "/ip4/5.6.7.8/tcp/2", "/dns4/x/tcp/3"]);
    }

    #[test]
    fn peer_file_names_are_safe() {
        assert_eq!(peer_file_name("onyx-probe"), "onyx-probe.json");
        assert_eq!(peer_file_name("../etc/passwd"), "_etc_passwd.json");
        assert_eq!(peer_file_name(""), "unknown");
    }

    #[test]
    fn records_heartbeat_by_node_id() {
        let dir = std::env::temp_dir().join(format!("onyx-rec-{}", rand::random::<u32>()));
        let msg = MeshMessage::AgentHeartbeat {
            agent: "onyx-node".into(),
            node_id: "peer-x".into(),
            status: "alive".into(),
            ts: chrono::Utc::now(),
            extra: None,
        };
        let data = serde_json::to_vec(&msg).unwrap();
        let (path, rec) = record_incoming(&dir, &data, Some("12D3src".into()), "12D3via".into(), "nexus/mesh/v0").unwrap();
        assert!(path.ends_with("peers/peer-x.json"));
        assert_eq!(rec["message_type"], "AgentHeartbeat");
        let log = fs::read_to_string(dir.join("peers/pulses.log")).unwrap();
        assert_eq!(log.lines().count(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    /// Two in-process listeners on loopback: B dials A, A must receive B's
    /// counter-pulse over the real libp2p transport.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_pair_exchanges_pulses() {
        let base = std::env::temp_dir().join(format!("onyx-pair-{}", rand::random::<u32>()));
        let port: u16 = 20000 + (rand::random::<u16>() % 20000);
        let mk = |name: &str, listen: String, peers: Vec<String>| {
            let dir = base.join(name);
            let cfg = ListenConfig {
                topic: "nexus/mesh/test".into(),
                interval_secs: 1,
                peers,
                listen_addrs: vec![listen],
                status_dir: dir.join("status"),
                mesh_key: dir.join("mesh.key"),
                enable_mdns: false,
                test_peer: true,
            };
            let id = NodeIdentity::new(name);
            let rt = RuntimeState::new(name, id.independent_id.as_str(), crate::Transport::None);
            (cfg, id, rt)
        };
        let (ca, ia, ra) = mk("node-a", format!("/ip4/127.0.0.1/tcp/{port}"), vec![]);
        let (cb, ib, rb) = mk("node-b", "/ip4/127.0.0.1/tcp/0".into(), vec![format!("/ip4/127.0.0.1/tcp/{port}")]);
        let target = ca.status_dir.join("peers").join("node-b.json");
        let a = tokio::spawn(run(ca, ia, ra));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let b = tokio::spawn(run(cb, ib, rb));
        let mut ok = false;
        for _ in 0..60 {
            if target.exists() { ok = true; break; }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        a.abort();
        b.abort();
        let _ = fs::remove_dir_all(&base);
        assert!(ok, "node-a never received node-b's pulse");
    }

    #[test]
    fn gossip_text_validation() {
        assert!(validate_gossip_text("").is_err());
        assert!(validate_gossip_text("   \n\t").is_err());
        assert_eq!(validate_gossip_text("  hello  ").unwrap(), "hello");
        let exact = "a".repeat(MAX_GOSSIP_BYTES);
        assert_eq!(validate_gossip_text(&exact).unwrap().len(), MAX_GOSSIP_BYTES);
        let too_long = "a".repeat(MAX_GOSSIP_BYTES + 1);
        let err = validate_gossip_text(&too_long).unwrap_err().to_string();
        assert!(err.contains("UTF-8 bytes"), "{err}");
        // 'é' is two UTF-8 bytes: 256 fit, 257 do not.
        let utf8_ok = "é".repeat(MAX_GOSSIP_BYTES / 2);
        assert_eq!(utf8_ok.len(), MAX_GOSSIP_BYTES);
        assert!(validate_gossip_text(&utf8_ok).is_ok());
        let utf8_over = "é".repeat(MAX_GOSSIP_BYTES / 2 + 1);
        assert!(utf8_over.len() > MAX_GOSSIP_BYTES);
        assert!(validate_gossip_text(&utf8_over).is_err());
    }

    #[test]
    fn incoming_gossip_goes_to_messages_log_not_peers() {
        let dir = std::env::temp_dir().join(format!("onyx-msg-{}", rand::random::<u32>()));
        let ts = chrono::Utc::now();
        let msg = MeshMessage::Gossip {
            from: "node-b".into(),
            text: "hello mesh".into(),
            ts,
        };
        let data = serde_json::to_vec(&msg).unwrap();
        match handle_incoming(&dir, &data, Some("12D3src".into()), "12D3via".into(), "nexus/mesh/v0").unwrap() {
            IncomingRecord::Message { record } => {
                assert_eq!(record["from"], "node-b");
                assert_eq!(record["text"], "hello mesh");
                assert_eq!(record["topic"], "nexus/mesh/v0");
                assert_eq!(record["from_peer"], "12D3src");
                assert_eq!(record["via_peer"], "12D3via");
            }
            IncomingRecord::Pulse { .. } => panic!("Gossip was routed as a pulse"),
        }
        let log = fs::read_to_string(dir.join("messages.log")).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(!dir.join("peers").exists());
        assert!(!dir.join("peers/pulses.log").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn heartbeat_still_writes_peers_after_gossip() {
        let dir = std::env::temp_dir().join(format!("onyx-mix-{}", rand::random::<u32>()));
        let gossip = MeshMessage::Gossip {
            from: "node-b".into(),
            text: "side channel".into(),
            ts: chrono::Utc::now(),
        };
        handle_incoming(
            &dir,
            &serde_json::to_vec(&gossip).unwrap(),
            Some("12D3src".into()),
            "12D3via".into(),
            "nexus/mesh/v0",
        )
        .unwrap();
        let hb = MeshMessage::AgentHeartbeat {
            agent: "onyx-node".into(),
            node_id: "peer-x".into(),
            status: "alive".into(),
            ts: chrono::Utc::now(),
            extra: None,
        };
        let (path, rec) = record_incoming(
            &dir,
            &serde_json::to_vec(&hb).unwrap(),
            Some("12D3src".into()),
            "12D3via".into(),
            "nexus/mesh/v0",
        )
        .unwrap();
        assert!(path.ends_with("peers/peer-x.json"));
        assert_eq!(rec["message_type"], "AgentHeartbeat");
        assert_eq!(fs::read_to_string(dir.join("messages.log")).unwrap().lines().count(), 1);
        assert_eq!(fs::read_to_string(dir.join("peers/pulses.log")).unwrap().lines().count(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn outbox_enqueue_and_list() {
        let dir = std::env::temp_dir().join(format!("onyx-out-{}", rand::random::<u32>()));
        assert!(enqueue_outbox(&dir, "node-a", "   ").is_err());
        let p1 = enqueue_outbox(&dir, "node-a", "  first  ").unwrap();
        let p2 = enqueue_outbox(&dir, "node-a", "second").unwrap();
        assert!(p1.exists());
        assert!(p2.exists());
        assert_ne!(p1, p2);
        let listed = list_outbox(&dir).unwrap();
        assert_eq!(listed.len(), 2);
        let m1: OutboxMessage = serde_json::from_slice(&fs::read(&listed[0]).unwrap()).unwrap();
        assert_eq!(m1.from, "node-a");
        assert_eq!(m1.text, "first");
        // in-progress tmp files are ignored
        fs::write(dir.join("outbox").join("partial.json.tmp"), b"{}").unwrap();
        assert_eq!(list_outbox(&dir).unwrap().len(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    /// Two in-process listeners: B enqueues a gossip message, A persists it
    /// in messages.log without treating it as a pulse.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_pair_exchanges_gossip() {
        let base = std::env::temp_dir().join(format!("onyx-gossip-{}", rand::random::<u32>()));
        let port: u16 = 20000 + (rand::random::<u16>() % 20000);
        let mk = |name: &str, listen: String, peers: Vec<String>| {
            let dir = base.join(name);
            let cfg = ListenConfig {
                topic: "nexus/mesh/test".into(),
                interval_secs: 1,
                peers,
                listen_addrs: vec![listen],
                status_dir: dir.join("status"),
                mesh_key: dir.join("mesh.key"),
                enable_mdns: false,
                test_peer: true,
            };
            let id = NodeIdentity::new(name);
            let rt = RuntimeState::new(name, id.independent_id.as_str(), crate::Transport::None);
            (cfg, id, rt)
        };
        let (ca, ia, ra) = mk("node-a", format!("/ip4/127.0.0.1/tcp/{port}"), vec![]);
        let (cb, ib, rb) = mk("node-b", "/ip4/127.0.0.1/tcp/0".into(), vec![format!("/ip4/127.0.0.1/tcp/{port}")]);
        let pulse_target = ca.status_dir.join("peers").join("node-b.json");
        let messages = ca.status_dir.join("messages.log");
        let b_status = cb.status_dir.clone();
        let a = tokio::spawn(run(ca, ia, ra));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let b = tokio::spawn(run(cb, ib, rb));
        let mut pulsed = false;
        for _ in 0..60 {
            if pulse_target.exists() {
                pulsed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(pulsed, "nodes never exchanged pulses; cannot send gossip");
        enqueue_outbox(&b_status, "node-b", "hello from b").unwrap();
        let mut got = false;
        for _ in 0..40 {
            if let Ok(log) = fs::read_to_string(&messages) {
                if log.contains("hello from b") {
                    got = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        a.abort();
        b.abort();
        if got {
            let log = fs::read_to_string(&messages).unwrap();
            let line: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
            assert_eq!(line["from"], "node-b");
            assert_eq!(line["text"], "hello from b");
            let pulses = fs::read_to_string(base.join("node-a/status/peers/pulses.log")).unwrap_or_default();
            assert!(!pulses.contains("hello from b"));
        }
        let _ = fs::remove_dir_all(&base);
        assert!(got, "node-a never persisted node-b's gossip in messages.log");
    }
}
