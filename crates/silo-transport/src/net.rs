use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::endpoint::transports::{PathSelection, PathSelectionContext, PathSelector};
use iroh::endpoint::{ConnectError, ConnectWithOptsError, ConnectingError, Connection, ConnectionError, PathList, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use tokio::sync::mpsc;

use crate::identity::Identity;
use crate::stream::BiStream;

/// Control-plane ALPN: framed JSON-RPC + per-block data streams.
pub const CTL_ALPN: &[u8] = b"silo/ctl/1";
/// Browser-block tunnels: one TCP connection per bi stream (see `tunnel`).
pub const TUNNEL_ALPN: &[u8] = b"silo/tunnel/1";
/// The login server (`docs/LOGIN_SERVER.md`): one bi stream per
/// connection carrying a login request and its answer.
pub const LOGIN_ALPN: &[u8] = b"silo/login/1";

/// Our own relays, shared with Meet: Mumbai, Frankfurt, N. Virginia
/// (`../meet/infra/relays`, `../meet/docs/RELAYS.md`). An endpoint makes the
/// one that answers fastest its home relay; a peer whose home is another
/// relay (n0's, in builds before this) is still reached through that one.
pub const RELAYS: [&str; 3] = ["https://relay-in.meet.pager.chat", "https://relay-eu.meet.pager.chat", "https://relay-us.meet.pager.chat"];

/// The UDP port our relays are asked on for this endpoint's public address
/// (iroh's default is 7842, which they answer too). Some routers give one
/// socket another public port for some destination ports, 7842 among them:
/// peers were then told a port that only the relay could use, and every
/// connection stayed on the relay. 3478 is STUN's port, which such routers
/// treat like the ports peers use. `docs/RELAYS.md` in Meet's repo.
const ADDRESS_DISCOVERY_PORT: u16 = 3478;

fn default_relays() -> RelayMode {
    let relays = RELAYS.iter().map(|url| {
        let mut relay = iroh::RelayConfig::from(url.parse::<RelayUrl>().expect("RELAYS are valid URLs"));
        relay.quic.as_mut().expect("address discovery is on by default").port = ADDRESS_DISCOVERY_PORT;
        relay
    });
    RelayMode::Custom(relays.collect::<RelayMap>())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RelayConfig {
    /// Our relays ([`RELAYS`]) plus n0 DNS/pkarr address lookup, which also
    /// finds a peer whose home relay changed since its address was saved.
    #[default]
    Default,
    /// A single self-hosted relay; no n0 services.
    Custom(RelayUrl),
    /// No relays and no n0 services: direct addresses / mDNS only.
    Disabled,
}

/// One iroh endpoint per process.
#[derive(Debug)]
pub struct Net {
    endpoint: Endpoint,
    router: Option<Router>,
}

/// Set to `1` (the test runner does): endpoints bind to loopback only and
/// skip mDNS, so nothing reaches the local network.
pub const LOOPBACK_ENV: &str = "SILO_NET_LOOPBACK";

/// Endpoint options. `Default` = our relays, mDNS off, normal path selection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetOptions {
    pub relay: RelayConfig,
    pub mdns: bool,
    /// Keep every connection on the path it was established on (the dialed
    /// address for clients, the peer's source address for servers). iroh
    /// still learns holepunch candidates but closes those paths instead of
    /// switching to them. For tests that route traffic through a proxy.
    pub pin_initial_path: bool,
    /// Fixed UDP port for the IPv4 and IPv6 sockets (unspecified address),
    /// so direct addresses stay valid across restarts. `None`: random.
    pub port: Option<u16>,
}

impl Net {
    pub async fn bind(identity: &Identity, relay: RelayConfig, mdns: bool) -> Result<Net> {
        let opts = NetOptions { relay, mdns, pin_initial_path: false, port: None };
        Net::bind_with(identity, opts).await
    }

    pub async fn bind_with(identity: &Identity, opts: NetOptions) -> Result<Net> {
        let NetOptions { relay, mdns, pin_initial_path, port } = opts;
        // Tests (`.config/nextest.toml`): this machine only, so macOS never
        // asks whether a test build may use the local network.
        let loopback = std::env::var_os(LOOPBACK_ENV).is_some_and(|v| v == "1");
        let builder = match relay {
            // After the preset, which sets n0's relays.
            RelayConfig::Default => Endpoint::builder(presets::N0).relay_mode(default_relays()),
            RelayConfig::Custom(url) => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::custom([url])),
            RelayConfig::Disabled => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
        };
        let mut builder = builder.secret_key(identity.secret().clone());
        if mdns && !loopback {
            builder = builder.address_lookup(MdnsAddressLookup::builder());
        }
        if pin_initial_path {
            builder = builder.path_selector(Arc::new(PinInitialPath));
        }
        if loopback {
            let port = port.unwrap_or(0);
            builder = builder
                .bind_addr((std::net::Ipv4Addr::LOCALHOST, port))
                .context("bind address")?
                .bind_addr((std::net::Ipv6Addr::LOCALHOST, port))
                .context("bind address")?;
        } else if let Some(port) = port {
            builder = builder
                .bind_addr((std::net::Ipv4Addr::UNSPECIFIED, port))
                .context("bind address")?
                .bind_addr((std::net::Ipv6Addr::UNSPECIFIED, port))
                .context("bind address")?;
        }
        let endpoint = builder.bind().await.context("bind iroh endpoint")?;
        Ok(Net { endpoint, router: None })
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Currently known address (id + home relay + direct addrs).
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Wait until a home relay (if any) is connected and addresses are known.
    pub async fn online(&self) {
        self.endpoint.online().await
    }

    /// Local UDP sockets (may be unspecified addresses such as 0.0.0.0).
    pub fn bound_sockets(&self) -> Vec<SocketAddr> {
        self.endpoint.bound_sockets()
    }

    pub async fn dial(&self, addr: impl Into<EndpointAddr>) -> Result<RemoteConn> {
        self.connect(addr.into(), CTL_ALPN).await
    }

    /// Connect with TUNNEL_ALPN; every bi stream is one tunnel.
    pub async fn dial_tunnel(&self, addr: impl Into<EndpointAddr>) -> Result<RemoteConn> {
        self.connect(addr.into(), TUNNEL_ALPN).await
    }

    /// Connect to a login server with LOGIN_ALPN.
    pub async fn dial_login(&self, addr: impl Into<EndpointAddr>) -> Result<RemoteConn> {
        self.connect(addr.into(), LOGIN_ALPN).await
    }

    async fn connect(&self, addr: EndpointAddr, alpn: &[u8]) -> Result<RemoteConn> {
        let id = addr.id;
        match self.endpoint.connect(addr, alpn).await {
            Ok(conn) => Ok(RemoteConn { conn }),
            Err(error) => match unreachable(&error) {
                Some(reason) => Err(Unreachable { id, reason }.into()),
                None => Err(error).with_context(|| format!("connect to {id}")),
            },
        }
    }

    /// Start accepting CTL_ALPN and TUNNEL_ALPN connections. Each CTL
    /// connection is delivered with its first bi stream once the peer has
    /// written on it; every TUNNEL bi stream is delivered on its own.
    pub fn serve(&mut self, backlog: usize) -> Result<(CtlIncoming, TunnelIncoming)> {
        if self.router.is_some() {
            bail!("serve called twice");
        }
        let (tx, rx) = mpsc::channel(backlog.max(1));
        let (tunnel_tx, tunnel_rx) = mpsc::channel(backlog.max(1));
        let router =
            Router::builder(self.endpoint.clone()).accept(CTL_ALPN, CtlHandler { tx }).accept(TUNNEL_ALPN, TunnelHandler { tx: tunnel_tx }).spawn();
        self.router = Some(router);
        Ok((CtlIncoming { rx }, TunnelIncoming { rx: tunnel_rx }))
    }

    /// Start accepting LOGIN_ALPN connections only (a login server's
    /// endpoint serves nothing else). Each is delivered with its first bi
    /// stream once the peer has written on it.
    pub fn serve_login(&mut self, backlog: usize) -> Result<LoginIncoming> {
        if self.router.is_some() {
            bail!("serve called twice");
        }
        let (tx, rx) = mpsc::channel(backlog.max(1));
        self.router = Some(Router::builder(self.endpoint.clone()).accept(LOGIN_ALPN, CtlHandler { tx }).spawn());
        Ok(CtlIncoming { rx })
    }

    /// Close all connections and the endpoint, waiting for a clean shutdown.
    pub async fn close(self) -> Result<()> {
        match self.router {
            Some(router) => router.shutdown().await.context("router shutdown")?,
            None => self.endpoint.close().await,
        }
        Ok(())
    }
}

/// A dial nobody answered. iroh gives up on a handshake after its idle
/// timeout (30 s), time to look the peer up and try its relay when the
/// addresses dialed are outdated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreachable {
    pub id: EndpointId,
    pub reason: &'static str,
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "connect to {}: {}", self.id, self.reason)
    }
}

impl std::error::Error for Unreachable {}

fn unreachable(error: &ConnectError) -> Option<&'static str> {
    match error {
        ConnectError::Connect { source: ConnectWithOptsError::NoAddress { .. }, .. } => Some("no address is known for it"),
        ConnectError::Connecting { source: ConnectingError::ConnectionError { source: ConnectionError::TimedOut, .. }, .. }
        | ConnectError::Connection { source: ConnectionError::TimedOut, .. } => Some("timed out: none of its addresses or relays answered"),
        _ => None,
    }
}

/// A connection's selected network path ([`RemoteConn::path`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathInfo {
    /// Through a relay server rather than straight to the peer.
    pub relay: bool,
    /// The peer's address, or the relay's URL.
    pub addr: String,
    pub rtt: Duration,
}

/// An established CTL_ALPN connection. Cheap to clone.
#[derive(Debug, Clone)]
pub struct RemoteConn {
    conn: Connection,
}

impl RemoteConn {
    /// Open a new bi stream. The peer only sees it after the first write.
    pub async fn open_stream(&self) -> Result<BiStream> {
        let (send, recv) = self.conn.open_bi().await.context("open bi stream")?;
        Ok(BiStream::new(send, recv))
    }

    /// Accept the next bi stream opened by the peer.
    pub async fn accept_stream(&self) -> Result<BiStream> {
        let (send, recv) = self.conn.accept_bi().await.context("accept bi stream")?;
        Ok(BiStream::new(send, recv))
    }

    pub fn remote_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    /// Currently open network paths of this connection.
    pub fn paths(&self) -> PathList<'_> {
        self.conn.paths()
    }

    /// Round-trip time of the selected path, if one is selected.
    pub fn rtt(&self) -> Option<Duration> {
        self.conn.paths().iter().find(|p| p.is_selected()).map(|p| p.rtt())
    }

    /// The selected path for logs: `direct <addr>` or `relay <url>`, and its
    /// RTT. A LAN host should be direct; a relay adds its round trip to
    /// every keystroke.
    pub fn path_summary(&self) -> Option<String> {
        let path = self.path()?;
        let kind = if path.relay { "relay" } else { "direct" };
        Some(format!("{kind} {}, rtt {:.1} ms", path.addr, path.rtt.as_secs_f64() * 1e3))
    }

    /// The selected path: through a relay or direct, where to, and its
    /// smoothed round-trip time (measured by QUIC, no extra traffic).
    pub fn path(&self) -> Option<PathInfo> {
        let paths = self.conn.paths();
        let path = paths.iter().find(|p| p.is_selected())?;
        Some(PathInfo { relay: path.is_relay(), addr: format!("{:?}", path.remote_addr()), rtt: path.rtt() })
    }

    /// Identifier unique among this process's live connections.
    pub fn id(&self) -> u64 {
        self.conn.stable_id() as u64
    }

    /// Resolves when the connection is closed, with the reason.
    pub async fn closed(&self) -> ConnectionError {
        self.conn.closed().await
    }

    pub fn close(&self, reason: &[u8]) {
        self.conn.close(0u32.into(), reason);
    }
}

/// Stream of accepted CTL_ALPN connections with their first bi stream.
#[derive(Debug)]
pub struct CtlIncoming {
    rx: mpsc::Receiver<(RemoteConn, BiStream)>,
}

impl CtlIncoming {
    /// `None` once the endpoint is shut down.
    pub async fn next(&mut self) -> Option<(RemoteConn, BiStream)> {
        self.rx.recv().await
    }
}

/// Accepted LOGIN_ALPN connections with their first bi stream.
pub type LoginIncoming = CtlIncoming;

#[derive(Debug)]
struct CtlHandler {
    tx: mpsc::Sender<(RemoteConn, BiStream)>,
}

impl ProtocolHandler for CtlHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let rc = RemoteConn { conn };
        let first = match rc.accept_stream().await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(remote = %rc.remote_id(), "no first ctl stream: {e:#}");
                return Ok(());
            }
        };
        if self.tx.send((rc.clone(), first)).await.is_err() {
            rc.close(b"server not accepting");
        }
        Ok(())
    }
}

/// Stream of TUNNEL_ALPN bi streams with their connection.
#[derive(Debug)]
pub struct TunnelIncoming {
    rx: mpsc::Receiver<(RemoteConn, BiStream)>,
}

impl TunnelIncoming {
    /// `None` once the endpoint is shut down.
    pub async fn next(&mut self) -> Option<(RemoteConn, BiStream)> {
        self.rx.recv().await
    }
}

#[derive(Debug)]
struct TunnelHandler {
    tx: mpsc::Sender<(RemoteConn, BiStream)>,
}

impl ProtocolHandler for TunnelHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let rc = RemoteConn { conn };
        while let Ok(stream) = rc.accept_stream().await {
            if self.tx.send((rc.clone(), stream)).await.is_err() {
                rc.close(b"server not accepting");
                break;
            }
        }
        Ok(())
    }
}

/// Never moves off the first selected path.
#[derive(Debug)]
struct PinInitialPath;

impl PathSelector for PinInitialPath {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let mut sel = PathSelection::none();
        if ctx.current().is_none()
            && let Some(first) = ctx.paths().next()
        {
            sel.set(&first);
        }
        sel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_relays_are_ours() {
        let RelayMode::Custom(map) = default_relays() else { panic!("custom relays") };
        assert_eq!(map.len(), RELAYS.len());
        for relay in map.relays::<Vec<_>>() {
            assert_eq!(relay.quic.as_ref().map(|quic| quic.port), Some(ADDRESS_DISCOVERY_PORT), "{}", relay.url);
        }
    }
}
