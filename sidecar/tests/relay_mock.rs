//! End-to-end tests of `relay::host` and `relay::connect` against a mock
//! management service (wiremock) and a mock relay: a local WebSocket server
//! that speaks SSH (russh) the way the Dev Tunnels relay does.
//!
//! What they cover:
//! - host: tokens come from the management API, the endpoint PUT carries the
//!   host token, the relay WebSocket carries `Authorization: tunnel <host jwt>`,
//!   the `tunnel-relay-host` subprotocol and the host id, the SSH session comes
//!   up, a dropped relay reconnects with a fresh token, and shutdown deletes the
//!   endpoint.
//! - connect: the connect token reaches the relay, the host key is checked
//!   against `hostPublicKeys`, and bytes sent to the local port travel over a
//!   `direct-tcpip` channel and back, before and after a reconnect.
//!
//! Not covered: the host's data path. The real relay opens a custom
//! `client-ssh-session-stream` channel to the host, which russh's server
//! cannot open, so that part is in the manual test in the README.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use devtunnel_sidecar::api::{Auth, ManagementClient};
use devtunnel_sidecar::relay::{self, HostOptions, PortInfo, RelayEvent};
use futures_util::{SinkExt, StreamExt};
use russh::server::{Auth as SshAuth, Msg, Session};
use russh::{Channel, ChannelMsg};
use russh_keys::PublicKeyBase64;
use russh_keys::key::KeyPair;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, Request as HttpRequest, Respond, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- mock relay

/// What the relay saw in one WebSocket upgrade.
#[derive(Debug, Clone, Default)]
struct Upgrade {
    path: String,
    authorization: Option<String>,
    protocol: Option<String>,
    host_id: Option<String>,
}

#[derive(Clone)]
enum Role {
    /// Accepts the host's primary session (kex, host key and cipher "none").
    Host,
    /// Serves clients with this host key and echoes `direct-tcpip` channels.
    Client(Arc<KeyPair>),
}

struct MockRelay {
    addr: SocketAddr,
    upgrades: Arc<Mutex<Vec<Upgrade>>>,
    /// `(host, port)` of each `direct-tcpip` channel a client opened.
    channels: Arc<Mutex<Vec<(String, u32)>>>,
    kill: watch::Sender<u64>,
}

impl MockRelay {
    async fn start(role: Role) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upgrades = Arc::new(Mutex::new(Vec::new()));
        let channels = Arc::new(Mutex::new(Vec::new()));
        let (kill, _) = watch::channel(0u64);
        let relay = Self {
            addr,
            upgrades: upgrades.clone(),
            channels: channels.clone(),
            kill: kill.clone(),
        };
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(
                    stream,
                    role.clone(),
                    upgrades.clone(),
                    channels.clone(),
                    kill.subscribe(),
                ));
            }
        });
        relay
    }

    fn uri(&self, path: &str) -> String {
        format!("ws://{}/{path}", self.addr)
    }

    fn upgrades(&self) -> Vec<Upgrade> {
        self.upgrades.lock().unwrap().clone()
    }

    fn channels(&self) -> Vec<(String, u32)> {
        self.channels.lock().unwrap().clone()
    }

    /// Drops every open connection, like a relay restart.
    fn drop_connections(&self) {
        self.kill.send_modify(|g| *g += 1);
    }
}

async fn serve(
    stream: TcpStream,
    role: Role,
    upgrades: Arc<Mutex<Vec<Upgrade>>>,
    channels: Arc<Mutex<Vec<(String, u32)>>>,
    mut kill: watch::Receiver<u64>,
) {
    let callback = |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
        let header = |name: &str| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        };
        let protocol = header("sec-websocket-protocol");
        upgrades.lock().unwrap().push(Upgrade {
            path: req.uri().path().to_string(),
            authorization: header("authorization"),
            protocol: protocol.clone(),
            host_id: header("x-tunnels-host-process-id"),
        });
        if let Some(p) = protocol {
            // Pick the first offered subprotocol, as the relay does.
            let first = p.split(',').next().unwrap_or_default().trim().to_string();
            resp.headers_mut()
                .insert("sec-websocket-protocol", first.parse().unwrap());
        }
        Ok(resp)
    };
    let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
        return;
    };

    // Bridge WebSocket binary frames to a byte stream for russh.
    let (ours, theirs) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let (mut sink, mut source) = ws.split();
        let (mut rd, mut wr) = tokio::io::split(ours);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                msg = source.next() => match msg {
                    Some(Ok(Message::Binary(b))) => {
                        if wr.write_all(&b).await.is_err() { break; }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
                n = rd.read(&mut buf) => match n {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sink.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                },
                _ = kill.changed() => break,
            }
        }
        // Dropping both halves closes the TCP connection without a goodbye.
    });

    let mut config = russh::server::Config {
        auth_rejection_time: Duration::ZERO,
        connection_timeout: None,
        ..Default::default()
    };
    match &role {
        Role::Host => {
            config.preferred = russh::Preferred {
                kex: &[russh::kex::NONE],
                key: &[russh_keys::key::NONE],
                cipher: &[russh::cipher::NONE],
                mac: russh::Preferred::DEFAULT.mac,
                compression: &["none"],
            };
        }
        Role::Client(key) => config.keys = vec![(**key).clone()],
    }
    let handler = SshHandler { channels };
    if let Ok(session) = russh::server::run_stream(Arc::new(config), theirs, handler).await {
        let _ = session.await;
    }
}

#[derive(Clone)]
struct SshHandler {
    channels: Arc<Mutex<Vec<(String, u32)>>>,
}

#[async_trait]
impl russh::server::Handler for SshHandler {
    type Error = russh::Error;

    async fn auth_none(self, _user: &str) -> Result<(Self, SshAuth), Self::Error> {
        Ok((self, SshAuth::Accept))
    }

    async fn channel_open_direct_tcpip(
        self,
        mut channel: Channel<Msg>,
        host: &str,
        port: u32,
        _originator: &str,
        _originator_port: u32,
        session: Session,
    ) -> Result<(Self, bool, Session), Self::Error> {
        self.channels.lock().unwrap().push((host.to_string(), port));
        // Stands in for the tunnel host's local service: echoes with a prefix.
        tokio::spawn(async move {
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => {
                        let mut reply = format!("echo:{port}:").into_bytes();
                        reply.extend_from_slice(&data);
                        if channel.data(&reply[..]).await.is_err() {
                            break;
                        }
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
            let _ = channel.eof().await;
            let _ = channel.close().await;
        });
        Ok((self, true, session))
    }
}

// ---------------------------------------------------------- mock service

fn client(server: &MockServer) -> ManagementClient {
    // `localhost`, not 127.0.0.1: the SDK puts the cluster in front of the
    // host name, and the sidecar pins `<cluster>.localhost` to this server.
    let base = format!("http://localhost:{}", server.address().port());
    ManagementClient::with_base(base.parse().unwrap(), Auth::User("github gho_user".into()))
}

/// Issues `<scope>-token-1`, `<scope>-token-2`, ... on each tunnel GET.
struct IssueTokens {
    scope: &'static str,
    count: Arc<AtomicUsize>,
    extra: Value,
}

impl Respond for IssueTokens {
    fn respond(&self, _: &HttpRequest) -> ResponseTemplate {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        let mut body = json!({
            "tunnelId": "alpha",
            "clusterId": "usw2",
            "accessTokens": { self.scope: format!("{}-token-{n}", self.scope) },
        });
        if let (Value::Object(b), Value::Object(e)) = (&mut body, &self.extra) {
            b.extend(e.clone());
        }
        ResponseTemplate::new(200).set_body_json(body)
    }
}

/// Answers the host's endpoint PUT like the service: the request body plus
/// relay URIs and the public URL format.
struct EndpointUpdate {
    host_relay_uri: String,
}

impl Respond for EndpointUpdate {
    fn respond(&self, req: &HttpRequest) -> ResponseTemplate {
        let mut body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
        body["hostRelayUri"] = json!(self.host_relay_uri);
        body["clientRelayUri"] = json!("ws://127.0.0.1:1/unused");
        body["portUriFormat"] = json!("https://alpha-{port}.usw2.devtunnels.ms/");
        ResponseTemplate::new(200).set_body_json(body)
    }
}

// ------------------------------------------------------------------ helpers

async fn next_event(rx: &mut mpsc::UnboundedReceiver<RelayEvent>) -> RelayEvent {
    tokio::time::timeout(WAIT, rx.recv())
        .await
        .expect("timed out waiting for a relay event")
        .expect("event stream ended")
}

/// Skips events until `pred` matches, returning the ones skipped and the match.
async fn wait_for(
    rx: &mut mpsc::UnboundedReceiver<RelayEvent>,
    pred: impl Fn(&RelayEvent) -> bool,
) -> (Vec<RelayEvent>, RelayEvent) {
    let mut seen = Vec::new();
    loop {
        let e = next_event(rx).await;
        if pred(&e) {
            return (seen, e);
        }
        seen.push(e);
    }
}

fn is_connected(e: &RelayEvent) -> bool {
    matches!(e, RelayEvent::Connected { .. })
}

async fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn round_trip(port: u16, msg: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(msg.as_bytes()).await.unwrap();
    let want = format!("echo:{port}:{msg}").len();
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    while got.len() < want {
        let n = tokio::time::timeout(WAIT, s.read(&mut buf))
            .await
            .expect("timed out reading the echo")
            .unwrap();
        assert!(n > 0, "connection closed after {got:?}");
        got.extend_from_slice(&buf[..n]);
    }
    String::from_utf8(got).unwrap()
}

// -------------------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_registers_reconnects_with_a_fresh_token_and_unregisters() {
    let relay = MockRelay::start(Role::Host).await;
    let server = MockServer::start().await;
    let issued = Arc::new(AtomicUsize::new(0));

    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .and(query_param("tokenScopes", "host"))
        .respond_with(IssueTokens {
            scope: "host",
            count: issued.clone(),
            extra: json!({}),
        })
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/tunnels/alpha/ports/4000"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"tunnelId": "alpha", "clusterId": "usw2", "portNumber": 4000}),
            ),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(r"^/tunnels/alpha/endpoints/[^/]+$"))
        .respond_with(EndpointUpdate {
            host_relay_uri: relay.uri("host"),
        })
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/tunnels/alpha/endpoints/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let mgmt = client(&server);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        relay::host(
            &mgmt,
            HostOptions {
                tunnel: "alpha.usw2".parse().unwrap(),
                ports: vec![4000],
                protocol: Some("http".into()),
            },
            move |e| {
                let _ = tx.send(e);
            },
            async {
                let _ = stopped.await;
            },
        )
        .await
    });

    // First connection.
    let (before, connected) = wait_for(&mut rx, is_connected).await;
    assert_eq!(before, vec![RelayEvent::Connecting { attempt: 1 }]);
    assert_eq!(
        connected,
        RelayEvent::Connected {
            ports: vec![PortInfo {
                port: 4000,
                address: "https://alpha-4000.usw2.devtunnels.ms/".into()
            }]
        }
    );

    // The relay restarts: the host reconnects with a newly issued token.
    relay.drop_connections();
    let (between, _) = wait_for(&mut rx, is_connected).await;
    assert!(
        matches!(between.first(), Some(RelayEvent::Disconnected { .. })),
        "{between:?}"
    );
    assert!(
        between.contains(&RelayEvent::Connecting { attempt: 2 }),
        "{between:?}"
    );

    let ups = relay.upgrades();
    assert_eq!(ups.len(), 2, "{ups:?}");
    assert_eq!(ups[0].authorization.as_deref(), Some("tunnel host-token-1"));
    assert_eq!(ups[1].authorization.as_deref(), Some("tunnel host-token-2"));
    for u in &ups {
        assert_eq!(u.path, "/host");
        assert_eq!(u.protocol.as_deref(), Some("tunnel-relay-host"));
        assert!(u.host_id.is_some(), "no host id header: {u:?}");
    }
    assert_eq!(
        ups[0].host_id, ups[1].host_id,
        "host id changed across reconnects"
    );

    stop.send(()).unwrap();
    let (_, last) = wait_for(&mut rx, |e| *e == RelayEvent::Stopped).await;
    assert_eq!(last, RelayEvent::Stopped);
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Service calls: each endpoint PUT carried the token current at the time,
    // and shutdown deleted the endpoint.
    let requests = server.received_requests().await.unwrap();
    let auth = |r: &HttpRequest| {
        r.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    let puts: Vec<_> = requests
        .iter()
        .filter(|r| r.method.as_str() == "PUT" && r.url.path().contains("/endpoints/"))
        .collect();
    assert_eq!(puts.len(), 2);
    assert_eq!(auth(puts[0]).as_deref(), Some("tunnel host-token-1"));
    assert_eq!(auth(puts[1]).as_deref(), Some("tunnel host-token-2"));
    let body: Value = serde_json::from_slice(&puts[0].body).unwrap();
    assert_eq!(body["connectionMode"], "TunnelRelay");
    assert!(
        body["hostPublicKeys"]
            .as_array()
            .is_some_and(|k| !k.is_empty()),
        "{body}"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.method.as_str() == "DELETE" && r.url.path().contains("/endpoints/")),
        "endpoint was not deleted on shutdown"
    );
    assert!(
        requests
            .iter()
            .all(|r| !auth(r).unwrap_or_default().contains("gho_user")
                || r.url.path() == "/tunnels/alpha"),
        "the user token went somewhere other than the token request"
    );
    assert_eq!(issued.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_forwards_local_ports_through_the_relay_and_reconnects() {
    let key = Arc::new(KeyPair::generate_ed25519().unwrap());
    let host_key = key.clone_public_key().unwrap().public_key_base64();
    let relay = MockRelay::start(Role::Client(key)).await;
    let port = free_port().await;

    let server = MockServer::start().await;
    let issued = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .and(query_param("tokenScopes", "connect"))
        .and(query_param("includePorts", "true"))
        .respond_with(IssueTokens {
            scope: "connect",
            count: issued.clone(),
            extra: json!({
                "ports": [{"portNumber": port, "protocol": "http"}],
                "endpoints": [{
                    "connectionMode": "TunnelRelay",
                    "hostId": "host-1",
                    "hostPublicKeys": [host_key],
                    "clientRelayUri": relay.uri("client"),
                }],
            }),
        })
        .mount(&server)
        .await;

    let mgmt = client(&server);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        relay::connect(
            &mgmt,
            &"alpha.usw2".parse().unwrap(),
            Vec::new(), // every port on the tunnel
            move |e| {
                let _ = tx.send(e);
            },
            async {
                let _ = stopped.await;
            },
        )
        .await
    });

    let (_, connected) = wait_for(&mut rx, is_connected).await;
    assert_eq!(
        connected,
        RelayEvent::Connected {
            ports: vec![PortInfo {
                port,
                address: format!("127.0.0.1:{port}")
            }]
        }
    );
    assert_eq!(
        round_trip(port, "hello").await,
        format!("echo:{port}:hello")
    );
    assert_eq!(
        relay.channels(),
        vec![("127.0.0.1".to_string(), port as u32)]
    );

    // The relay restarts: the client reconnects with a new connect token and
    // the same local port works again.
    relay.drop_connections();
    let (between, _) = wait_for(&mut rx, is_connected).await;
    assert!(
        matches!(between.first(), Some(RelayEvent::Disconnected { .. })),
        "{between:?}"
    );
    assert_eq!(
        round_trip(port, "again").await,
        format!("echo:{port}:again")
    );

    let ups = relay.upgrades();
    assert_eq!(ups.len(), 2, "{ups:?}");
    assert_eq!(
        ups[0].authorization.as_deref(),
        Some("tunnel connect-token-1")
    );
    assert_eq!(
        ups[1].authorization.as_deref(),
        Some("tunnel connect-token-2")
    );
    for u in &ups {
        assert_eq!(u.path, "/client");
        assert_eq!(u.protocol.as_deref(), Some("tunnel-relay-client"));
    }

    stop.send(()).unwrap();
    wait_for(&mut rx, |e| *e == RelayEvent::Stopped).await;
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(issued.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_rejects_a_relay_with_the_wrong_host_key() {
    let relay =
        MockRelay::start(Role::Client(Arc::new(KeyPair::generate_ed25519().unwrap()))).await;
    let advertised = KeyPair::generate_ed25519()
        .unwrap()
        .clone_public_key()
        .unwrap()
        .public_key_base64();
    let port = free_port().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .respond_with(IssueTokens {
            scope: "connect",
            count: Arc::new(AtomicUsize::new(0)),
            extra: json!({
                "ports": [{"portNumber": port}],
                "endpoints": [{
                    "connectionMode": "TunnelRelay",
                    "hostId": "host-1",
                    "hostPublicKeys": [advertised],
                    "clientRelayUri": relay.uri("client"),
                }],
            }),
        })
        .mount(&server)
        .await;

    let mgmt = client(&server);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        relay::connect(
            &mgmt,
            &"alpha.usw2".parse().unwrap(),
            vec![port],
            move |e| {
                let _ = tx.send(e);
            },
            async {
                let _ = stopped.await;
            },
        )
        .await
    });

    let (before, e) = wait_for(&mut rx, |e| {
        matches!(
            e,
            RelayEvent::Disconnected { .. } | RelayEvent::Connected { .. }
        )
    })
    .await;
    assert_eq!(before, vec![RelayEvent::Connecting { attempt: 1 }]);
    assert!(matches!(e, RelayEvent::Disconnected { .. }), "{e:?}");
    // Nothing listens on the local port when the relay is not trusted.
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());

    stop.send(()).unwrap();
    wait_for(&mut rx, |e| *e == RelayEvent::Stopped).await;
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
