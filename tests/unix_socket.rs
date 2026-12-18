#![cfg(all(unix, feature = "tokio"))]

use amq_protocol::{
    frame::{AMQPFrame, gen_frame, parse_frame},
    protocol::{AMQPClass, connection},
};
use async_rs::Runtime;
use lapin::{
    BasicProperties, Connection, ConnectionProperties, ErrorKind,
    options::{BasicGetOptions, BasicPublishOptions, QueueDeclareOptions, QueueDeleteOptions},
    types::FieldTable,
    uri::AMQPUri,
};
use std::{
    io::{Read, Write},
    net::{Shutdown, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A socket path in the temporary directory, removed on drop.
struct SocketPath(PathBuf);

impl SocketPath {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // Socket paths are limited to about 100 bytes: a long TMPDIR, as on
        // macOS, may not leave room for the name.
        let mut dir = std::env::temp_dir();
        if dir.as_os_str().len() > 40 {
            dir = PathBuf::from("/tmp");
        }
        let file = format!("lapin-{name}-{}-{nanos}.sock", std::process::id());
        Self(dir.join(file))
    }

    fn listen(&self) -> UnixListener {
        UnixListener::bind(&self.0).unwrap()
    }
}

impl AsRef<Path> for SocketPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn accept(listener: &UnixListener) -> UnixStream {
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    stream
}

fn send_method(stream: &mut impl Write, method: connection::AMQPMethod) {
    let frame = AMQPFrame::Method(0, AMQPClass::Connection(method));
    let bytes = gen_frame(&frame)(Vec::new().into()).unwrap().into_inner().0;
    stream.write_all(&bytes).unwrap();
}

fn read_method(stream: &mut impl Read) -> connection::AMQPMethod {
    let mut header = [0; 7];
    stream.read_exact(&mut header).unwrap();
    let size = u32::from_be_bytes(header[3..7].try_into().unwrap()) as usize;
    assert!(size < 4096, "unexpected frame size: {size}");
    let mut bytes = vec![0; 7 + size + 1];
    bytes[..7].copy_from_slice(&header);
    stream.read_exact(&mut bytes[7..]).unwrap();
    match parse_frame(bytes.as_slice()).unwrap().1 {
        AMQPFrame::Method(0, AMQPClass::Connection(method)) => method,
        frame => panic!("unexpected frame: {frame:?}"),
    }
}

/// Play the broker side of the handshake, returning the virtual host the
/// client opened.
fn handshake(stream: &mut (impl Read + Write)) -> String {
    let mut header = [0; 8];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header, b"AMQP\0\0\x09\x01");
    send_method(
        stream,
        connection::AMQPMethod::Start(connection::Start {
            version_major: 0,
            version_minor: 9,
            mechanisms: "PLAIN".into(),
            locales: "en_US".into(),
            ..Default::default()
        }),
    );
    assert!(matches!(
        read_method(stream),
        connection::AMQPMethod::StartOk(_)
    ));
    send_method(
        stream,
        connection::AMQPMethod::Tune(connection::Tune {
            channel_max: 16,
            frame_max: 4096,
            heartbeat: 0,
        }),
    );
    assert!(matches!(
        read_method(stream),
        connection::AMQPMethod::TuneOk(_)
    ));
    let vhost = match read_method(stream) {
        connection::AMQPMethod::Open(open) => open.virtual_host.to_string(),
        method => panic!("unexpected method: {method:?}"),
    };
    send_method(
        stream,
        connection::AMQPMethod::OpenOk(connection::OpenOk {}),
    );
    vhost
}

fn close(stream: &mut (impl Read + Write)) {
    assert!(matches!(
        read_method(stream),
        connection::AMQPMethod::Close(_)
    ));
    send_method(
        stream,
        connection::AMQPMethod::CloseOk(connection::CloseOk {}),
    );
}

fn properties(retries: usize) -> ConnectionProperties {
    ConnectionProperties::default().configure_backoff(|backoff| {
        backoff
            .with_min_delay(Duration::from_millis(1))
            .with_max_delay(Duration::from_millis(10))
            .with_max_times(retries)
    })
}

async fn join(server: thread::JoinHandle<()>) {
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn connects_through_a_unix_socket() {
    let path = SocketPath::new("connect");
    let listener = path.listen();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        assert_eq!(handshake(&mut stream), "vhost");
        close(&mut stream);
    });

    // The host and port are not dialed.
    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_unix_with_runtime(
            &path,
            "amqp://unreachable.invalid:1/vhost",
            properties(0),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("connect over the UNIX socket hung")
    .unwrap();
    assert!(connection.status().connected());
    assert_eq!(connection.configuration().channel_max(), 16);
    connection.close(200, "done".into()).await.unwrap();
    join(server).await;
}

#[tokio::test]
async fn reconnects_through_the_same_unix_socket() {
    let path = SocketPath::new("reconnect");
    let listener = path.listen();
    let (reconnected, wait_reconnected) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream);
        // Lose the connection: recovery dials the socket again.
        stream.shutdown(Shutdown::Both).unwrap();
        let mut stream = accept(&listener);
        handshake(&mut stream);
        reconnected.send(()).unwrap();
        close(&mut stream);
    });

    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_unix_with_runtime(
            &path,
            "amqp://localhost",
            properties(16).enable_auto_recover(),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("connect over the UNIX socket hung")
    .unwrap();
    tokio::task::spawn_blocking(move || wait_reconnected.recv_timeout(TIMEOUT))
        .await
        .unwrap()
        .expect("the connection was not recovered through the UNIX socket");
    let deadline = Instant::now() + TIMEOUT;
    while !connection.status().connected() {
        assert!(Instant::now() < deadline, "recovery did not complete");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    connection.close(200, "done".into()).await.unwrap();
    join(server).await;
}

#[tokio::test]
async fn missing_unix_socket_fails_to_connect() {
    let path = SocketPath::new("missing");
    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_unix_with_runtime(
            &path,
            "amqp://localhost",
            properties(0),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("connect to a missing UNIX socket hung")
    .unwrap_err();
    assert!(
        matches!(error.kind(), ErrorKind::IOError(error) if error.kind() == std::io::ErrorKind::NotFound),
        "unexpected error: {error}"
    );
}

#[cfg(any(feature = "rustls", feature = "native-tls", feature = "openssl"))]
#[tokio::test]
async fn amqps_runs_tls_over_the_unix_socket() {
    let path = SocketPath::new("tls");
    let listener = path.listen();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        // A TLS handshake record holding a ClientHello.
        let mut header = [0; 5];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(header[0], 0x16, "expected a TLS handshake record");
        let size = u16::from_be_bytes([header[3], header[4]]) as usize;
        let mut hello = vec![0; size];
        stream.read_exact(&mut hello).unwrap();
        assert_eq!(hello[0], 0x01, "expected a ClientHello");
        // The URI's host is the server name.
        assert!(
            hello
                .windows(b"rabbitmq.test".len())
                .any(|window| window == b"rabbitmq.test"),
            "the ClientHello does not name the URI's host"
        );
    });

    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_unix_with_runtime(
            &path,
            "amqps://rabbitmq.test",
            properties(0),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("TLS over the UNIX socket hung")
    .unwrap_err();
    assert!(error.is_io_error(), "unexpected error: {error}");
    join(server).await;
}

/// A UNIX socket relaying every connection to a TCP address.
struct Relay {
    path: SocketPath,
    connections: Arc<AtomicUsize>,
    sockets: Arc<Mutex<Vec<TcpStream>>>,
}

impl Relay {
    fn start(upstream: String) -> Self {
        let path = SocketPath::new("relay");
        let listener = path.listen();
        let relay = Self {
            path,
            connections: Arc::default(),
            sockets: Arc::default(),
        };
        let connections = relay.connections.clone();
        let sockets = relay.sockets.clone();
        thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                let server = TcpStream::connect(&upstream).expect("broker unreachable");
                connections.fetch_add(1, Ordering::SeqCst);
                sockets.lock().unwrap().push(server.try_clone().unwrap());
                let (mut client_read, mut client_write) = (client.try_clone().unwrap(), client);
                let (mut server_read, mut server_write) = (server.try_clone().unwrap(), server);
                thread::spawn(move || {
                    let _ = std::io::copy(&mut client_read, &mut server_write);
                    let _ = server_write.shutdown(Shutdown::Both);
                    let _ = client_read.shutdown(Shutdown::Both);
                });
                thread::spawn(move || {
                    let _ = std::io::copy(&mut server_read, &mut client_write);
                    let _ = client_write.shutdown(Shutdown::Both);
                    let _ = server_read.shutdown(Shutdown::Both);
                });
            }
        });
        relay
    }

    /// Cut every relayed connection.
    fn cut(&self) {
        for socket in self.sockets.lock().unwrap().drain(..) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

#[tokio::test]
async fn broker_through_a_unix_socket() {
    let broker: AMQPUri = std::env::var("AMQP_ADDR")
        .unwrap_or_else(|_| "amqp://127.0.0.1:5672/%2f".into())
        .parse()
        .expect("invalid AMQP_ADDR");
    let relay = Relay::start(format!(
        "{}:{}",
        broker.authority.host, broker.authority.port
    ));
    let uri = std::env::var("AMQP_ADDR").unwrap_or_else(|_| "amqp://127.0.0.1:5672/%2f".into());
    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_unix_with_runtime(
            &relay.path,
            &uri,
            properties(64).enable_auto_recover(),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("connection stayed pending")
    .expect("connection failed");
    let channel = connection.create_channel().await.expect("create_channel");
    let queue = format!(
        "lapin-unix-socket-{}",
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    channel
        .queue_declare(
            queue.clone().into(),
            QueueDeclareOptions::durable(),
            FieldTable::default(),
        )
        .await
        .expect("queue_declare");

    let round_trip = async |payload: &[u8]| {
        loop {
            let published = async {
                channel
                    .basic_publish(
                        "".into(),
                        queue.clone().into(),
                        BasicPublishOptions::default(),
                        payload,
                        BasicProperties::default(),
                    )
                    .await?
                    .await
            };
            match published.await {
                Ok(_) => break,
                // The connection is being recovered.
                Err(error) => channel
                    .wait_for_recovery(error)
                    .await
                    .expect("wait_for_recovery"),
            }
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(message) = channel
                .basic_get(queue.clone().into(), BasicGetOptions { no_ack: true })
                .await
                .expect("basic_get")
            {
                assert_eq!(message.data, payload);
                break;
            }
            assert!(Instant::now() < deadline, "message not delivered");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    round_trip(b"before").await;
    assert_eq!(relay.connections.load(Ordering::SeqCst), 1);

    // Recovery reconnects through the UNIX socket. Wait for it to dial before
    // using the channel again.
    relay.cut();
    let deadline = Instant::now() + TIMEOUT;
    while relay.connections.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "recovery did not reconnect");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::timeout(TIMEOUT, round_trip(b"after"))
        .await
        .expect("no round trip after recovery");
    assert_eq!(relay.connections.load(Ordering::SeqCst), 2);

    channel
        .queue_delete(queue.into(), QueueDeleteOptions::default())
        .await
        .expect("queue_delete");
    connection.close(200, "OK".into()).await.expect("close");
}
