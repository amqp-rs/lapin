#![cfg(feature = "tokio")]

//! Content-header frames received from the server are bounded by memory, not
//! by the negotiated frame_max.
//!
//! A content header cannot be split across frames. RabbitMQ accepts one from a
//! publisher whose payload reaches frame_max, relays it unchanged and adds
//! headers on redelivery, so a consumer can receive a content-header frame
//! larger than the frame_max it negotiated. The fake broker below sends such
//! frames.

use amq_protocol::{
    frame::{AMQPContentHeader, AMQPFrame, gen_frame, parse_frame},
    protocol::{AMQPClass, basic, channel, connection},
};
use async_rs::Runtime;
use futures_lite::stream::StreamExt;
use lapin::{
    BasicProperties, Connection, ConnectionProperties, ErrorKind,
    options::BasicConsumeOptions,
    types::{AMQPValue, FieldTable, LongString},
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(10);
/// RabbitMQ's default frame_max.
const FRAME_MAX: u32 = 128 * 1024;
const FRAME_OVERHEAD: usize = 8;
/// The bound on an inbound content header with a smaller negotiated frame_max.
const HEADER_CAP: usize = 16 * 1024 * 1024;
const FRAME_ERROR: u16 = 501;
const BODY: &[u8] = b"body";

/// What the fake broker sends after the Basic.Deliver.
enum Content {
    /// A content header with this payload size, then the body.
    Header(usize),
    /// Only the 7-byte frame header of a content header with this payload size.
    HeaderPrefix(usize),
    /// A content header, then a body frame with this payload size.
    Body(usize),
}

#[tokio::test]
async fn header_payload_of_exactly_frame_max_is_accepted() {
    // The largest header RabbitMQ accepts from a publisher and relays as is.
    accepted(FRAME_MAX, FRAME_MAX as usize).await;
}

#[tokio::test]
async fn header_grown_on_redelivery_is_accepted() {
    // x-acquired-count and x-delivery-count, added by a quorum queue on
    // redelivery after a lost connection.
    accepted(FRAME_MAX, FRAME_MAX as usize + 52).await;
}

#[tokio::test]
async fn header_past_the_initial_buffer_is_accepted_with_a_small_frame_max() {
    // Twice the initial receive buffer, 16 times the smallest frame_max.
    accepted(8192, 128 * 1024).await;
}

#[tokio::test]
async fn header_over_the_memory_cap_is_a_frame_error() {
    let message = refused(Content::HeaderPrefix(HEADER_CAP - FRAME_OVERHEAD + 1)).await;
    assert_eq!(
        message,
        format!("frame too large: {} bytes", HEADER_CAP + 1)
    );
}

#[tokio::test]
async fn body_over_frame_max_is_still_a_frame_error() {
    let message = refused(Content::Body(FRAME_MAX as usize - FRAME_OVERHEAD + 1)).await;
    assert_eq!(message, format!("frame too large: {} bytes", FRAME_MAX + 1));
}

/// The client consumes the delivery whole, then closes the connection.
async fn accepted(frame_max: u32, header_payload: usize) {
    let (uri, broker) = broker(frame_max, Content::Header(header_payload));
    let connection = connect(&uri).await;
    let mut consumer = consume(&connection).await;
    let delivery = tokio::time::timeout(TIMEOUT, consumer.next())
        .await
        .expect("no delivery")
        .expect("consumer ended")
        .expect("delivery failed");
    assert_eq!(delivery.data, BODY);
    let headers = delivery.properties.headers().as_ref().expect("no headers");
    assert_eq!(
        headers.inner().get("padding"),
        Some(&AMQPValue::LongString(padding(header_payload))),
    );
    connection.close(200, "done".into()).await.expect("close");
    let close = join(broker).await.expect("no Connection.Close");
    assert_eq!(close.reply_code, 200, "unexpected close: {close:?}");
}

/// The client fails the connection with a FRAME_ERROR, whose message is
/// returned.
async fn refused(content: Content) -> String {
    let (uri, broker) = broker(FRAME_MAX, content);
    let connection = connect(&uri).await;
    let mut consumer = consume(&connection).await;
    let error = match tokio::time::timeout(TIMEOUT, consumer.next())
        .await
        .expect("consumer did not end")
    {
        Some(Err(error)) => error,
        next => panic!("expected a consumer error: {next:?}"),
    };
    let ErrorKind::ProtocolError(error) = error.kind() else {
        panic!("expected a protocol error: {error:?}");
    };
    assert_eq!(error.get_id(), FRAME_ERROR, "unexpected error: {error:?}");
    // The client may drop the socket before its Connection.Close goes out.
    if let Some(close) = join(broker).await {
        assert_eq!(close.reply_code, FRAME_ERROR, "unexpected close: {close:?}");
    }
    error.get_message().to_string()
}

async fn connect(uri: &str) -> Connection {
    tokio::time::timeout(
        TIMEOUT,
        Connection::connect_with_runtime(
            uri,
            ConnectionProperties::default(),
            Runtime::tokio_current(),
        ),
    )
    .await
    .expect("connect hung")
    .expect("connect failed")
}

async fn consume(connection: &Connection) -> lapin::Consumer {
    let channel = connection.create_channel().await.expect("create_channel");
    channel
        .basic_consume(
            "queue".into(),
            "consumer".into(),
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .expect("basic_consume")
}

async fn join(broker: thread::JoinHandle<Option<connection::Close>>) -> Option<connection::Close> {
    tokio::task::spawn_blocking(move || broker.join().unwrap())
        .await
        .unwrap()
}

/// Starts a fake broker that accepts one connection, opens a channel and a
/// consumer, sends one delivery, and returns the Connection.Close the client
/// sends next, if any before the socket ends.
fn broker(
    frame_max: u32,
    content: Content,
) -> (String, thread::JoinHandle<Option<connection::Close>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let broker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        handshake(&mut stream, frame_max);

        match read_frame(&mut stream) {
            AMQPFrame::Method(1, AMQPClass::Channel(channel::AMQPMethod::Open(_))) => {}
            frame => panic!("expected Channel.Open: {frame:?}"),
        }
        send(
            &mut stream,
            &AMQPFrame::Method(
                1,
                AMQPClass::Channel(channel::AMQPMethod::OpenOk(channel::OpenOk {})),
            ),
        );
        match read_frame(&mut stream) {
            AMQPFrame::Method(1, AMQPClass::Basic(basic::AMQPMethod::Consume(_))) => {}
            frame => panic!("expected Basic.Consume: {frame:?}"),
        }
        send(
            &mut stream,
            &AMQPFrame::Method(
                1,
                AMQPClass::Basic(basic::AMQPMethod::ConsumeOk(basic::ConsumeOk {
                    consumer_tag: "consumer".into(),
                })),
            ),
        );
        send(
            &mut stream,
            &AMQPFrame::Method(
                1,
                AMQPClass::Basic(basic::AMQPMethod::Deliver(basic::Deliver {
                    consumer_tag: "consumer".into(),
                    delivery_tag: 1,
                    redelivered: false,
                    exchange: "".into(),
                    routing_key: "queue".into(),
                })),
            ),
        );
        match content {
            Content::Header(payload) => {
                let header = content_header(payload, BODY.len());
                assert_eq!(header.len(), payload + FRAME_OVERHEAD);
                stream.write_all(&header).unwrap();
                send(&mut stream, &AMQPFrame::Body(1, BODY.to_vec()));
            }
            Content::HeaderPrefix(payload) => {
                let mut prefix = vec![2, 0, 1];
                prefix.extend_from_slice(&u32::try_from(payload).unwrap().to_be_bytes());
                stream.write_all(&prefix).unwrap();
            }
            Content::Body(payload) => {
                stream.write_all(&content_header(0x100, payload)).unwrap();
                send(&mut stream, &AMQPFrame::Body(1, vec![b'b'; payload]));
            }
        }

        // The client may close the channel first; the delivery is not acked.
        loop {
            match try_read_frame(&mut stream)? {
                AMQPFrame::Method(
                    0,
                    AMQPClass::Connection(connection::AMQPMethod::Close(close)),
                ) => {
                    send_connection(
                        &mut stream,
                        connection::AMQPMethod::CloseOk(connection::CloseOk {}),
                    );
                    return Some(close);
                }
                AMQPFrame::Method(1, AMQPClass::Channel(channel::AMQPMethod::Close(_))) => send(
                    &mut stream,
                    &AMQPFrame::Method(
                        1,
                        AMQPClass::Channel(channel::AMQPMethod::CloseOk(channel::CloseOk {})),
                    ),
                ),
                frame => panic!("expected Connection.Close: {frame:?}"),
            }
        }
    });
    (uri, broker)
}

fn handshake(stream: &mut TcpStream, frame_max: u32) {
    let mut header = [0; 8];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header, b"AMQP\0\0\x09\x01");
    send_connection(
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
        read_connection(stream),
        connection::AMQPMethod::StartOk(_)
    ));
    send_connection(
        stream,
        connection::AMQPMethod::Tune(connection::Tune {
            channel_max: 16,
            frame_max,
            heartbeat: 0,
        }),
    );
    match read_connection(stream) {
        connection::AMQPMethod::TuneOk(tune_ok) => assert_eq!(tune_ok.frame_max, frame_max),
        method => panic!("expected TuneOk: {method:?}"),
    }
    assert!(matches!(
        read_connection(stream),
        connection::AMQPMethod::Open(_)
    ));
    send_connection(
        stream,
        connection::AMQPMethod::OpenOk(connection::OpenOk {}),
    );
}

/// A content-header frame on channel 1 with this payload size, padded through
/// a `padding` header.
fn content_header(payload: usize, body_size: usize) -> Vec<u8> {
    serialize(&header_frame(padding(payload), body_size))
}

/// The `padding` header value that brings a content header to this payload
/// size.
fn padding(payload: usize) -> LongString {
    let unpadded = serialize(&header_frame(LongString::default(), 0)).len() - FRAME_OVERHEAD;
    vec![b'p'; payload - unpadded].into()
}

fn header_frame(padding: LongString, body_size: usize) -> AMQPFrame {
    let mut headers = FieldTable::default();
    headers.insert("padding".into(), AMQPValue::LongString(padding));
    AMQPFrame::Header(
        1,
        AMQPContentHeader {
            class_id: 60,
            body_size: body_size as u64,
            properties: BasicProperties::default().with_headers(headers),
        },
    )
}

fn serialize(frame: &AMQPFrame) -> Vec<u8> {
    gen_frame(frame)(Vec::new().into()).unwrap().into_inner().0
}

fn send(stream: &mut TcpStream, frame: &AMQPFrame) {
    stream.write_all(&serialize(frame)).unwrap();
}

fn send_connection(stream: &mut TcpStream, method: connection::AMQPMethod) {
    send(stream, &AMQPFrame::Method(0, AMQPClass::Connection(method)));
}

fn read_connection(stream: &mut TcpStream) -> connection::AMQPMethod {
    match read_frame(stream) {
        AMQPFrame::Method(0, AMQPClass::Connection(method)) => method,
        frame => panic!("expected a connection method: {frame:?}"),
    }
}

fn read_frame(stream: &mut TcpStream) -> AMQPFrame {
    try_read_frame(stream).expect("socket ended")
}

/// The next frame, or `None` if the socket ends before one starts.
fn try_read_frame(stream: &mut TcpStream) -> Option<AMQPFrame> {
    let mut header = [0; 7];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
            ) =>
        {
            return None;
        }
        Err(error) => panic!("read failed: {error}"),
    }
    let size = u32::from_be_bytes(header[3..7].try_into().unwrap()) as usize;
    assert!(size < 4096, "unexpected frame size: {size}");
    let mut bytes = vec![0; 7 + size + 1];
    bytes[..7].copy_from_slice(&header);
    stream.read_exact(&mut bytes[7..]).unwrap();
    Some(parse_frame(bytes.as_slice()).unwrap().1)
}
