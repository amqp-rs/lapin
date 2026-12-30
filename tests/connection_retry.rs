#![cfg(feature = "tokio")]

use amq_protocol::{
    frame::{AMQPFrame, gen_frame, parse_frame},
    protocol::{AMQPClass, basic, channel, connection},
};
use async_rs::Runtime;
use futures_lite::StreamExt;
use lapin::{
    BasicProperties, Connection, ConnectionProperties, ErrorKind, Event, PublisherConfirm,
    auth::AuthProvider,
    options::{BasicPublishOptions, BasicQosOptions},
    types::{LongString, ShortString},
};
use std::{
    future::Future,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);

struct DialDrop(std::sync::mpsc::Sender<()>);

impl Drop for DialDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[tokio::test]
async fn canceling_pending_connect_aborts_tcp_dial() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
    let dial = async move |_, _| {
        let _guard = DialDrop(dropped_tx.clone());
        let _ = started_tx.send(());
        std::future::pending().await
    };
    let mut connection = Box::pin(Connection::connector(
        "amqp://127.0.0.1".parse().unwrap(),
        Runtime::tokio_current(),
        dial,
        ConnectionProperties::default(),
    ));
    let started = tokio::task::spawn_blocking(move || started_rx.recv_timeout(TIMEOUT));
    tokio::select! {
        result = &mut connection => panic!("dial unexpectedly completed: {result:?}"),
        result = started => result.unwrap().unwrap(),
    }
    drop(connection);
    tokio::task::spawn_blocking(move || dropped_rx.recv_timeout(TIMEOUT))
        .await
        .unwrap()
        .expect("canceling connect did not drop the pending TCP dial");
}

fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                // The fake broker reads and writes with blocking calls and timeouts. On
                // Windows an accepted socket inherits the listener's non-blocking mode.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                stream.set_write_timeout(Some(TIMEOUT)).unwrap();
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client did not retry TCP");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    }
}

fn read_header(stream: &mut TcpStream) {
    let mut header = [0; 8];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header, b"AMQP\0\0\x09\x01");
}

fn send_method(stream: &mut TcpStream, method: connection::AMQPMethod) {
    let frame = AMQPFrame::Method(0, AMQPClass::Connection(method));
    let bytes = gen_frame(&frame)(Vec::new().into()).unwrap().into_inner().0;
    stream.write_all(&bytes).unwrap();
}

fn read_method(stream: &mut TcpStream) -> connection::AMQPMethod {
    read_method_up_to(stream, 4096)
}

fn read_method_up_to(stream: &mut TcpStream, max_size: usize) -> connection::AMQPMethod {
    match read_frame(stream, max_size) {
        AMQPFrame::Method(0, AMQPClass::Connection(method)) => method,
        frame => panic!("unexpected frame: {frame:?}"),
    }
}

fn read_frame(stream: &mut TcpStream, max_size: usize) -> AMQPFrame {
    let mut header = [0; 7];
    stream.read_exact(&mut header).unwrap();
    let size = u32::from_be_bytes(header[3..7].try_into().unwrap()) as usize;
    assert!(size < max_size, "unexpected frame size: {size}");
    let mut bytes = vec![0; 7 + size + 1];
    bytes[..7].copy_from_slice(&header);
    stream.read_exact(&mut bytes[7..]).unwrap();
    parse_frame(bytes.as_slice()).unwrap().1
}

fn send_start(stream: &mut TcpStream) {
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
}

/// The broker side of a successful handshake.
fn handshake(stream: &mut TcpStream, heartbeat: u16) {
    read_header(stream);
    send_start(stream);
    assert!(matches!(
        read_method(stream),
        connection::AMQPMethod::StartOk(_)
    ));
    send_method(
        stream,
        connection::AMQPMethod::Tune(connection::Tune {
            channel_max: 16,
            frame_max: 128 * 1024,
            heartbeat,
        }),
    );
    assert!(matches!(
        read_method(stream),
        connection::AMQPMethod::TuneOk(_)
    ));
    assert!(matches!(
        read_method(stream),
        connection::AMQPMethod::Open(_)
    ));
    send_method(
        stream,
        connection::AMQPMethod::OpenOk(connection::OpenOk {}),
    );
}

fn open_channel(stream: &mut TcpStream) {
    assert!(matches!(
        read_frame(stream, 4096),
        AMQPFrame::Method(1, AMQPClass::Channel(channel::AMQPMethod::Open(_)))
    ));
    let frame = AMQPFrame::Method(
        1,
        AMQPClass::Channel(channel::AMQPMethod::OpenOk(channel::OpenOk {})),
    );
    let bytes = gen_frame(&frame)(Vec::new().into()).unwrap().into_inner().0;
    stream.write_all(&bytes).unwrap();
}

/// The broker side of a reconnection that recovers channel 1 and receives a
/// publish on it, until the client closes it.
fn serve_recovered_connection(listener: &TcpListener) {
    let mut stream = accept(listener);
    handshake(&mut stream, 0);
    open_channel(&mut stream);
    assert!(matches!(
        read_frame(&mut stream, 4096),
        AMQPFrame::Method(1, AMQPClass::Basic(basic::AMQPMethod::Publish(_)))
    ));
    assert!(matches!(
        read_frame(&mut stream, 4096),
        AMQPFrame::Header(1, ..)
    ));
    assert!(matches!(
        read_frame(&mut stream, 128 * 1024),
        AMQPFrame::Body(1, payload) if payload.len() == PAYLOAD
    ));
    assert!(matches!(
        read_method(&mut stream),
        connection::AMQPMethod::Close(_)
    ));
    send_method(
        &mut stream,
        connection::AMQPMethod::CloseOk(connection::CloseOk {}),
    );
}

async fn connect_with_channel(uri: &str) -> (Connection, lapin::Channel) {
    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(
            uri,
            properties(16).enable_auto_recover(),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("connection stayed pending")
    .unwrap();
    let channel = tokio::time::timeout(TIMEOUT, connection.create_channel())
        .await
        .expect("channel creation stayed pending")
        .unwrap();
    (connection, channel)
}

/// The size of a published message, which fits in a single body frame: the
/// frame that settles a publish once written is then the one buffered.
const PAYLOAD: usize = 64 * 1024;

fn publish(channel: &lapin::Channel) -> impl Future<Output = lapin::Result<PublisherConfirm>> {
    let channel = channel.clone();
    async move {
        let payload = vec![0; PAYLOAD];
        channel
            .basic_publish(
                "".into(),
                "queue".into(),
                BasicPublishOptions::default(),
                &payload,
                BasicProperties::default(),
            )
            .await
    }
}

/// Publishes until a publish fails, which it returns. Returns once no publish
/// completed for a while: the broker does not read, so the client buffers
/// what it cannot write.
async fn publish_until_stalled(channel: &lapin::Channel) -> tokio::task::JoinHandle<lapin::Error> {
    let published = Arc::new(AtomicUsize::new(0));
    let publisher = tokio::spawn({
        let channel = channel.clone();
        let published = published.clone();
        async move {
            loop {
                if let Err(error) = publish(&channel).await {
                    return error;
                }
                published.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    tokio::time::timeout(TIMEOUT, async {
        let mut last = published.load(Ordering::Relaxed);
        let mut since = Instant::now();
        while since.elapsed() < Duration::from_millis(500) {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let current = published.load(Ordering::Relaxed);
            if current != last {
                last = current;
                since = Instant::now();
            }
        }
    })
    .await
    .expect("publishes never backed up");
    publisher
}

/// Waits for recovery through the error of the failed publish, publishes
/// again, then closes the connection.
async fn recover_and_close(
    connection: Connection,
    channel: lapin::Channel,
    error: lapin::Error,
    server: thread::JoinHandle<()>,
) {
    tokio::time::timeout(TIMEOUT, channel.wait_for_recovery(error))
        .await
        .expect("connection did not recover")
        .expect("the publish error does not wait for recovery");
    assert!(channel.status().connected());
    tokio::time::timeout(TIMEOUT, publish(&channel))
        .await
        .expect("publish after recovery stayed pending")
        .expect("publish after recovery failed");
    tokio::time::timeout(TIMEOUT, connection.close(200, "done".into()))
        .await
        .unwrap()
        .unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn unlimited_server_offer_keeps_buffers_bounded() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 0,
                frame_max: 0,
                heartbeat: 0,
            }),
        );
        match read_method(&mut stream) {
            connection::AMQPMethod::TuneOk(tune) => assert_eq!(tune.frame_max, 16 * 1024 * 1024),
            method => panic!("unexpected method: {method:?}"),
        }
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Close(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::CloseOk(connection::CloseOk {}),
        );
    });

    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(0), Runtime::tokio_current()),
    )
    .await
    .expect("unlimited frame offer hung")
    .unwrap();
    assert_eq!(connection.configuration().frame_max(), 16 * 1024 * 1024);
    connection.close(200, "done".into()).await.unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn outbound_handshake_frame_grows_past_initial_buffer() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert!(matches!(
            read_method_up_to(&mut stream, 256 * 1024),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 16,
                frame_max: 4096,
                heartbeat: 0,
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::TuneOk(_)
        ));
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Close(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::CloseOk(connection::CloseOk {}),
        );
    });
    let options = properties(0).with_client_property("large".into(), "x".repeat(128 * 1024).into());
    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, options, Runtime::tokio_current()),
    )
    .await
    .expect("large handshake frame hung")
    .unwrap();
    connection.close(200, "done".into()).await.unwrap();
    server.join().unwrap();
}

/// Answers a challenge only if it arrived intact.
struct ExpectChallenge(Vec<u8>);

impl AuthProvider for ExpectChallenge {
    fn mechanism(&self) -> ShortString {
        "PLAIN".into()
    }

    fn auth_starter(&self) -> Result<LongString, String> {
        Ok("credentials".into())
    }

    fn continue_auth(&self, challenge: LongString) -> Result<LongString, String> {
        if challenge.as_bytes() == self.0 {
            Ok("response".into())
        } else {
            Err("the challenge was corrupted".into())
        }
    }
}

#[tokio::test]
async fn inbound_handshake_frame_grows_past_initial_buffer() {
    const INITIAL_BUFFER_SIZE: usize = 64 * 1024;
    let challenge = (0..100 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let expected = challenge.clone();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        // Once this Start is consumed, the receive buffer's read position is
        // close to its end: the Secure that follows wraps around before the
        // buffer grows to hold it.
        let start = |padding: usize| {
            let mut server_properties = lapin::types::FieldTable::default();
            server_properties.insert(
                "padding".into(),
                lapin::types::AMQPValue::LongString(vec![b'p'; padding].into()),
            );
            AMQPFrame::Method(
                0,
                AMQPClass::Connection(connection::AMQPMethod::Start(connection::Start {
                    version_major: 0,
                    version_minor: 9,
                    mechanisms: "PLAIN".into(),
                    locales: "en_US".into(),
                    server_properties,
                })),
            )
        };
        let serialize =
            |frame: &AMQPFrame| gen_frame(frame)(Vec::new().into()).unwrap().into_inner().0;
        let unpadded = serialize(&start(0)).len();
        let start = serialize(&start(INITIAL_BUFFER_SIZE - 100 - unpadded));
        assert_eq!(start.len(), INITIAL_BUFFER_SIZE - 100);
        stream.write_all(&start).unwrap();
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Secure(connection::Secure {
                challenge: challenge.into(),
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::SecureOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 16,
                frame_max: 4096,
                heartbeat: 0,
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::TuneOk(_)
        ));
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Close(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::CloseOk(connection::CloseOk {}),
        );
    });
    let options = properties(0).with_auth_provider(ExpectChallenge(expected));
    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, options, Runtime::tokio_current()),
    )
    .await
    .expect("large inbound frame hung")
    .unwrap();
    connection.close(200, "done".into()).await.unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[cfg(any(feature = "rustls", feature = "native-tls", feature = "openssl"))]
#[tokio::test]
async fn uri_connection_timeout_bounds_the_dial() {
    let listener = listener();
    let uri = format!(
        "amqps://{}/?connection_timeout=200",
        listener.local_addr().unwrap()
    );
    let (done, wait_done) = std::sync::mpsc::channel::<()>();
    // A peer that accepts the TCP connection but never answers the TLS
    // handshake keeps the dial pending.
    let server = thread::spawn(move || {
        let _stream = accept(&listener);
        let _ = wait_done.recv_timeout(TIMEOUT);
    });
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(0), Runtime::tokio_current()),
    )
    .await
    .expect("the dial outlived the URI's connection_timeout")
    .unwrap_err();
    assert!(
        matches!(error.kind(), ErrorKind::IOError(error) if error.kind() == std::io::ErrorKind::TimedOut),
        "unexpected error: {error}"
    );
    assert!(started.elapsed() >= Duration::from_millis(200));
    done.send(()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn oversized_outbound_handshake_frame_fails_instead_of_retrying_forever() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let options =
        properties(0).with_client_property("huge".into(), "x".repeat(16 * 1024 * 1024).into());
    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, options, Runtime::tokio_current()),
    )
    .await
    .expect("oversized outbound frame left connect pending")
    .unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::SerialisationError(_)));
    server.join().unwrap();
}

#[tokio::test]
async fn oversized_inbound_header_fails_before_payload_arrives() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        stream.write_all(&[1, 0, 0, 1, 0, 0, 1]).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(0), Runtime::tokio_current()),
    )
    .await
    .expect("oversized inbound frame left connect pending")
    .unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::ProtocolError(_)));
    server.join().unwrap();
}

#[tokio::test]
async fn canceling_pending_connect_closes_the_handshake_socket() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let (header_seen, wait_header) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        header_seen.send(()).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });

    // Cancel once the handshake is in progress, whatever the runner's load.
    let mut connect = Box::pin(Connection::connect_with_runtime(
        &uri,
        properties(0),
        Runtime::tokio_current(),
    ));
    let header = tokio::task::spawn_blocking(move || wait_header.recv_timeout(TIMEOUT));
    tokio::select! {
        _ = &mut connect => panic!("connect completed without a broker"),
        seen = header => seen.unwrap().unwrap(),
    }
    drop(connect);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

struct WakeSignal(std::sync::mpsc::Sender<()>);

impl std::task::Wake for WakeSignal {
    fn wake(self: std::sync::Arc<Self>) {
        let _ = self.0.send(());
    }
}

#[tokio::test]
async fn dropping_a_connect_completed_by_open_ok_closes_gracefully() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 16,
                frame_max: 4096,
                heartbeat: 0,
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::TuneOk(_)
        ));
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        // The broker completed this connection: it expects a Close.
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Close(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::CloseOk(connection::CloseOk {}),
        );
    });

    let mut connect = Box::pin(Connection::connect_with_runtime(
        &uri,
        properties(0),
        Runtime::tokio_current(),
    ));
    let (woken, wait_woken) = std::sync::mpsc::channel();
    let waker = std::task::Waker::from(std::sync::Arc::new(WakeSignal(woken)));
    assert!(
        connect
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    // Open-Ok resolved the connect, which is dropped before it is polled again.
    tokio::task::spawn_blocking(move || wait_woken.recv_timeout(TIMEOUT))
        .await
        .unwrap()
        .expect("the handshake did not complete");
    drop(connect);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn explicit_close_does_not_reconnect_after_socket_failure() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 16,
                frame_max: 4096,
                heartbeat: 0,
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::TuneOk(_)
        ));
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Close(_)
        ));
        drop(stream);
        thread::sleep(Duration::from_millis(100));
        assert!(matches!(listener.accept(), Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock));
    });

    let connection = Connection::connect_with_runtime(
        &uri,
        properties(3).enable_auto_recover(),
        Runtime::tokio_current(),
    )
    .await
    .unwrap();
    let closed = tokio::time::timeout(TIMEOUT, connection.close(200, "done".into()))
        .await
        .expect("close did not settle");
    // The socket died before Close-Ok: the close settles with that failure.
    assert!(closed.is_err());
    // Join off the runtime: lapin must keep running while the server checks
    // that no reconnection arrives.
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
    assert!(!connection.status().reconnecting());
    assert!(!connection.status().connected());
}

#[tokio::test]
async fn dropping_connection_while_reconnecting_stops_retry() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let (disconnect, proceed) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 16,
                frame_max: 4096,
                heartbeat: 0,
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::TuneOk(_)
        ));
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        proceed.recv_timeout(TIMEOUT).unwrap();
        drop(stream);
        thread::sleep(Duration::from_millis(400));
        if let Ok((mut retry, _)) = listener.accept() {
            retry
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            loop {
                match retry.read(&mut [0; 1024]) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(error) => panic!("reconnect socket survived handle drop: {error}"),
                }
            }
        }
        assert!(matches!(listener.accept(), Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock));
    });

    let options = ConnectionProperties::default()
        .enable_auto_recover()
        .configure_backoff(|backoff| {
            backoff
                .with_min_delay(Duration::from_secs(2))
                .with_max_delay(Duration::from_secs(2))
                .with_max_times(3)
        });
    let connection = Connection::connect_with_runtime(&uri, options, Runtime::tokio_current())
        .await
        .unwrap();
    let status = connection.status().clone();
    disconnect.send(()).unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while !status.reconnecting() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("connection did not enter recovery");
    tokio::time::timeout(
        Duration::from_secs(1),
        tokio::task::spawn_blocking(move || connection.run()),
    )
    .await
    .expect("IO thread stayed in reconnect backoff after handle drop")
    .unwrap()
    .ok();
    tokio::time::timeout(Duration::from_millis(100), async {
        while status.reconnecting() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("dropping the connection did not end recovery");
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
    assert!(
        status.closed(),
        "shutdown was overwritten by recovery failure"
    );
}

#[tokio::test]
async fn io_error_with_buffered_frames_recovers() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let (cut, wait_cut) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream, 0);
        open_channel(&mut stream);
        // Stop reading so that the publishes back up in the client, then
        // drop the socket with unread data.
        wait_cut.recv_timeout(TIMEOUT).unwrap();
        drop(stream);
        serve_recovered_connection(&listener);
    });

    let (connection, channel) = connect_with_channel(&uri).await;
    let publisher = publish_until_stalled(&channel).await;
    cut.send(()).unwrap();

    let error = tokio::time::timeout(TIMEOUT, publisher)
        .await
        .expect("the stalled publish did not settle")
        .unwrap();
    assert!(error.is_io_error(), "unexpected publish error: {error}");
    recover_and_close(connection, channel, error, server).await;
}

#[tokio::test]
async fn missing_heartbeat_with_buffered_frames_recovers() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream, 1);
        open_channel(&mut stream);
        // Neither read nor write, and keep the socket open, as a peer that
        // froze would: only the heartbeat timeout can start recovery.
        serve_recovered_connection(&listener);
        drop(stream);
    });

    let (connection, channel) = connect_with_channel(&uri).await;
    let publisher = publish_until_stalled(&channel).await;

    let error = tokio::time::timeout(TIMEOUT, publisher)
        .await
        .expect("the stalled publish did not settle")
        .unwrap();
    assert!(
        matches!(error.kind(), ErrorKind::MissingHeartbeatError),
        "unexpected publish error: {error}"
    );
    recover_and_close(connection, channel, error, server).await;
}

#[tokio::test]
async fn close_from_the_broker_is_answered() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let (close, wait_close) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream, 0);
        wait_close.recv_timeout(TIMEOUT).unwrap();
        send_close(&mut stream, CONNECTION_FORCED);
        expect_close_ok(&mut stream);
    });

    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(0), Runtime::tokio_current()),
    )
    .await
    .expect("connection stayed pending")
    .unwrap();
    let mut events = connection.events_listener();
    close.send(()).unwrap();

    let error = tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Event::Error(error) = events.next().await.expect("the events ended") {
                break error;
            }
        }
    })
    .await
    .expect("no error event");
    assert_closed_by_broker(&error, CONNECTION_FORCED);
    assert!(connection.status().errored());
    join(server).await;
}

#[tokio::test]
async fn close_from_the_broker_is_answered_before_recovering() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream, 0);
        open_channel(&mut stream);
        assert!(matches!(
            read_frame(&mut stream, 4096),
            AMQPFrame::Method(1, AMQPClass::Basic(basic::AMQPMethod::Qos(_)))
        ));
        send_close(&mut stream, CONNECTION_FORCED);
        expect_close_ok(&mut stream);
        serve_recovered_connection(&listener);
    });

    let (connection, channel) = connect_with_channel(&uri).await;
    // The broker closes the connection instead of answering.
    let error = tokio::time::timeout(TIMEOUT, channel.basic_qos(1, BasicQosOptions::default()))
        .await
        .expect("the pending call did not settle")
        .unwrap_err();
    assert_closed_by_broker(&error, CONNECTION_FORCED);
    recover_and_close(connection, channel, error, server).await;
}

#[tokio::test]
async fn close_from_the_broker_during_the_handshake_is_answered() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_start(&mut stream);
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_close(&mut stream, NOT_ALLOWED);
        expect_close_ok(&mut stream);
    });

    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(0), Runtime::tokio_current()),
    )
    .await
    .expect("connection stayed pending")
    .unwrap_err();
    assert_closed_by_broker(&error, NOT_ALLOWED);
    join(server).await;
}

#[tokio::test]
async fn close_from_the_broker_is_answered_behind_buffered_frames() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let (close, wait_close) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream, 0);
        open_channel(&mut stream);
        // Stop reading so that the publishes back up in the client, then
        // read again behind the close.
        wait_close.recv_timeout(TIMEOUT).unwrap();
        send_close(&mut stream, CONNECTION_FORCED);
        thread::sleep(Duration::from_millis(100));
        expect_close_ok(&mut stream);
        serve_recovered_connection(&listener);
    });

    let (connection, channel) = connect_with_channel(&uri).await;
    let publisher = publish_until_stalled(&channel).await;
    close.send(()).unwrap();

    let error = tokio::time::timeout(TIMEOUT, publisher)
        .await
        .expect("the stalled publish did not settle")
        .unwrap();
    assert_closed_by_broker(&error, CONNECTION_FORCED);
    recover_and_close(connection, channel, error, server).await;
}

#[tokio::test]
async fn close_from_a_broker_that_does_not_read_recovers() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let (close, wait_close) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        handshake(&mut stream, 0);
        open_channel(&mut stream);
        wait_close.recv_timeout(TIMEOUT).unwrap();
        send_close(&mut stream, CONNECTION_FORCED);
        // Never read again, and keep the socket open.
        serve_recovered_connection(&listener);
        drop(stream);
    });

    let (connection, channel) = connect_with_channel(&uri).await;
    let publisher = publish_until_stalled(&channel).await;
    close.send(()).unwrap();

    let error = tokio::time::timeout(TIMEOUT, publisher)
        .await
        .expect("the stalled publish did not settle")
        .unwrap();
    assert_closed_by_broker(&error, CONNECTION_FORCED);
    recover_and_close(connection, channel, error, server).await;
}

const CONNECTION_FORCED: u16 = 320;
const NOT_ALLOWED: u16 = 530;

fn send_close(stream: &mut TcpStream, reply_code: u16) {
    send_method(
        stream,
        connection::AMQPMethod::Close(connection::Close {
            reply_code,
            reply_text: "closed by the test".into(),
            class_id: 0,
            method_id: 0,
        }),
    );
}

/// Reads whole frames until the Connection.CloseOk, which must be the last
/// thing the client sends.
fn expect_close_ok(stream: &mut TcpStream) {
    loop {
        let mut first = [0];
        let read = stream.peek(&mut first).expect("no Connection.CloseOk");
        assert_ne!(read, 0, "the socket ended without a Connection.CloseOk");
        if let AMQPFrame::Method(0, AMQPClass::Connection(method)) = read_frame(stream, 128 * 1024)
        {
            assert!(
                matches!(method, connection::AMQPMethod::CloseOk(_)),
                "unexpected method: {method:?}"
            );
            break;
        }
    }
    assert_eq!(
        stream.read(&mut [0]).unwrap(),
        0,
        "data behind the Connection.CloseOk"
    );
}

fn assert_closed_by_broker(error: &lapin::Error, reply_code: u16) {
    assert!(
        matches!(error.kind(), ErrorKind::ProtocolError(error) if error.get_id() == reply_code),
        "unexpected error: {error}"
    );
}

async fn join(server: thread::JoinHandle<()>) {
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn listener() -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn properties(retries: usize) -> ConnectionProperties {
    ConnectionProperties::default().configure_backoff(|backoff| {
        backoff
            .with_min_delay(Duration::from_millis(1))
            .with_max_delay(Duration::from_millis(1))
            .with_max_times(retries)
    })
}

struct FailingAuth {
    fail_starter: bool,
}

impl AuthProvider for FailingAuth {
    fn mechanism(&self) -> ShortString {
        "PLAIN".into()
    }

    fn auth_starter(&self) -> Result<LongString, String> {
        if self.fail_starter {
            Err("starter failed".into())
        } else {
            Ok("credentials".into())
        }
    }

    fn continue_auth(&self, _: LongString) -> Result<LongString, String> {
        Err("challenge failed".into())
    }
}

#[tokio::test]
async fn authentication_provider_errors_reject_connect() {
    for fail_starter in [true, false] {
        let listener = listener();
        let uri = format!("amqp://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            read_header(&mut stream);
            send_method(
                &mut stream,
                connection::AMQPMethod::Start(connection::Start {
                    version_major: 0,
                    version_minor: 9,
                    mechanisms: "PLAIN".into(),
                    locales: "en_US".into(),
                    ..Default::default()
                }),
            );
            if !fail_starter {
                assert!(matches!(
                    read_method(&mut stream),
                    connection::AMQPMethod::StartOk(_)
                ));
                send_method(
                    &mut stream,
                    connection::AMQPMethod::Secure(connection::Secure {
                        challenge: "challenge".into(),
                    }),
                );
            }
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });

        let error = tokio::time::timeout(
            TIMEOUT,
            Connection::connect_with_runtime(
                &uri,
                properties(0).with_auth_provider(FailingAuth { fail_starter }),
                Runtime::tokio_current(),
            ),
        )
        .await
        .expect("authentication error left connect pending")
        .unwrap_err();
        assert!(matches!(error.kind(), ErrorKind::AuthProviderError(_)));
        server.join().unwrap();
    }
}

#[tokio::test]
async fn initial_half_close_retries_handshake_on_new_socket() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let mut stream = accept(&listener);
            read_header(&mut stream);
            stream.shutdown(Shutdown::Write).unwrap();
            // Keep the read half open until the client abandons this socket.
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        }
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_method(
            &mut stream,
            connection::AMQPMethod::Start(connection::Start {
                version_major: 0,
                version_minor: 9,
                mechanisms: "PLAIN".into(),
                locales: "en_US".into(),
                ..Default::default()
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::Tune(connection::Tune {
                channel_max: 16,
                frame_max: 4096,
                heartbeat: 0,
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::TuneOk(_)
        ));
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Open(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::OpenOk(connection::OpenOk {}),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::Close(_)
        ));
        send_method(
            &mut stream,
            connection::AMQPMethod::CloseOk(connection::CloseOk {}),
        );
    });

    let connection = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(2), Runtime::tokio_current()),
    )
    .await
    .expect("initial connection stayed pending")
    .expect("initial connection failed instead of retrying");
    assert!(connection.status().connected());
    tokio::time::timeout(TIMEOUT, connection.close(200, "test complete".into()))
        .await
        .unwrap()
        .unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn initial_half_close_rejects_when_retries_are_exhausted() {
    for retries in [0, 2] {
        let listener = listener();
        let uri = format!("amqp://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for _ in 0..=retries {
                let mut stream = accept(&listener);
                read_header(&mut stream);
                stream.shutdown(Shutdown::Write).unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            }
        });
        let error = tokio::time::timeout(
            TIMEOUT,
            Connection::connect_with_runtime(&uri, properties(retries), Runtime::tokio_current()),
        )
        .await
        .expect("exhausted connection stayed pending")
        .unwrap_err();
        assert!(matches!(error.kind(), ErrorKind::IOError(error)
            if error.kind() == std::io::ErrorKind::ConnectionAborted));
        server.join().unwrap();
    }
}

#[tokio::test]
async fn half_close_after_start_rejects_instead_of_replaying_authentication() {
    let listener = listener();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        read_header(&mut stream);
        send_method(
            &mut stream,
            connection::AMQPMethod::Start(connection::Start {
                version_major: 0,
                version_minor: 9,
                mechanisms: "PLAIN".into(),
                locales: "en_US".into(),
                ..Default::default()
            }),
        );
        assert!(matches!(
            read_method(&mut stream),
            connection::AMQPMethod::StartOk(_)
        ));
        stream.shutdown(Shutdown::Write).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let error = tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(&uri, properties(2), Runtime::tokio_current()),
    )
    .await
    .expect("handshake stayed pending after EOF")
    .unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::IOError(error)
        if error.kind() == std::io::ErrorKind::ConnectionAborted));
    server.join().unwrap();
}
