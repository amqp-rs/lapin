#![cfg(feature = "tokio")]

//! What the broker sends on a channel behind its own Channel.Close.
//!
//! RabbitMQ sends the deliveries it has under way for the consumers of a
//! channel behind the Channel.Close it ends that channel with, until it gets
//! the Close-Ok. The fake broker below does so at each step of that close. It
//! allows one channel, so the next one takes the id of the closed one.

use amq_protocol::{
    frame::{AMQPContentHeader, AMQPFrame, gen_frame, parse_frame},
    protocol::{AMQPClass, basic, channel, connection},
};
use async_rs::Runtime;
use futures_lite::StreamExt;
use lapin::{
    BasicProperties, Channel, Connection, ConnectionProperties, Consumer, ErrorKind,
    options::{BasicConsumeOptions, QueueDeclareOptions},
    types::FieldTable,
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn deliveries_behind_a_broker_channel_close_leave_the_connection_open() {
    deliveries_behind_a_broker_channel_close(ConnectionProperties::default()).await;
}

/// The channel is not recovered: its consumer ends too, and dropping it
/// neither cancels the consumer of the next channel nor starts a recovery.
#[tokio::test]
async fn deliveries_behind_a_broker_channel_close_start_no_recovery() {
    let properties = ConnectionProperties::default().enable_auto_recover();
    deliveries_behind_a_broker_channel_close(properties).await;
}

async fn deliveries_behind_a_broker_channel_close(properties: ConnectionProperties) {
    let (uri, broker) = broker(|stream| {
        expect_open(stream);
        send_channel(stream, channel::AMQPMethod::OpenOk(channel::OpenOk {}));
        accept_consumer(stream);
        assert!(matches!(
            read_frame(stream),
            AMQPFrame::Method(1, AMQPClass::Queue(_))
        ));
        // The close comes between the frames of a delivery.
        let [method, header, body] = delivery(1);
        send(stream, &method);
        send(stream, &header);
        send_channel(stream, broker_close());
        send(stream, &body);
        send_delivery(stream, 2);
        expect_close_ok(stream);
        // Answered behind these deliveries: they find the channel gone.
        assert!(matches!(
            read_frame(stream),
            AMQPFrame::Method(
                0,
                AMQPClass::Connection(connection::AMQPMethod::UpdateSecret(_))
            )
        ));
        send_delivery(stream, 3);
        send_connection(
            stream,
            connection::AMQPMethod::UpdateSecretOk(connection::UpdateSecretOk {}),
        );
        expect_open(stream);
        send_delivery(stream, 4);
        send_channel(stream, channel::AMQPMethod::OpenOk(channel::OpenOk {}));
        accept_consumer(stream);
        send_delivery(stream, 5);
    });
    let test = async {
        let connection = connect(&uri, properties).await;
        let channel = connection.create_channel().await.unwrap();
        let mut consumer = consume(&channel).await;
        // It fails once the channel is removed.
        channel
            .queue_declare(
                "missing".into(),
                QueueDeclareOptions {
                    passive: true,
                    ..Default::default()
                },
                FieldTable::default(),
            )
            .await
            .unwrap_err();
        consumer.next().await.unwrap().unwrap_err();
        assert!(consumer.next().await.is_none(), "the consumer goes on");
        connection
            .update_secret("secret".into(), "reason".into())
            .await
            .expect("the connection failed with its channel");

        let channel = connection.create_channel().await.unwrap();
        assert_eq!(channel.id(), 1);
        let mut next = consume(&channel).await;
        drop(consumer);
        let delivery = next.next().await.unwrap().unwrap();
        assert_eq!(delivery.delivery_tag, 5);
        connection.close(200, "done".into()).await.unwrap();
    };
    tokio::time::timeout(TIMEOUT, test).await.unwrap();
    broker.join().unwrap();
}

#[tokio::test]
async fn broker_channel_close_crossing_a_close_leaves_the_connection_open() {
    broker_channel_close_crossing_a_close(false).await;
}

#[tokio::test]
async fn broker_channel_close_crossing_a_drop_leaves_the_connection_open() {
    broker_channel_close_crossing_a_close(true).await;
}

/// A broker that closed the channel answers a Channel.Close that crosses its
/// own, and frees the id once it gets the Close-Ok.
async fn broker_channel_close_crossing_a_close(dropped: bool) {
    let (uri, broker) = broker(|stream| {
        expect_open(stream);
        send_channel(stream, channel::AMQPMethod::OpenOk(channel::OpenOk {}));
        assert!(matches!(
            read_frame(stream),
            AMQPFrame::Method(1, AMQPClass::Channel(channel::AMQPMethod::Close(_)))
        ));
        send_channel(stream, broker_close());
        send_channel(stream, channel::AMQPMethod::CloseOk(channel::CloseOk {}));
        expect_close_ok(stream);
        expect_open(stream);
        send_channel(stream, channel::AMQPMethod::OpenOk(channel::OpenOk {}));
    });
    let test = async {
        let connection = connect(&uri, ConnectionProperties::default()).await;
        let channel = connection.create_channel().await.unwrap();
        if dropped {
            drop(channel);
        } else {
            // It may report the error the broker closed the channel for.
            let _ = channel.close(200, "done".into()).await;
        }
        let channel = loop {
            match connection.create_channel().await {
                Err(error) if matches!(error.kind(), ErrorKind::ChannelsLimitReached) => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                result => break result.unwrap(),
            }
        };
        assert_eq!(channel.id(), 1);
        connection.close(200, "done".into()).await.unwrap();
    };
    tokio::time::timeout(TIMEOUT, test).await.unwrap();
    broker.join().unwrap();
}

async fn connect(uri: &str, properties: ConnectionProperties) -> Connection {
    Connection::connect_with_runtime(uri, properties, Runtime::tokio_current())
        .await
        .unwrap()
}

async fn consume(channel: &Channel) -> Consumer {
    channel
        .basic_consume(
            "queue".into(),
            "consumer".into(),
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap()
}

/// Starts a fake broker that accepts one connection, plays `script` on it,
/// then waits for its close.
fn broker(
    script: impl FnOnce(&mut TcpStream) + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("amqp://{}", listener.local_addr().unwrap());
    let broker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        handshake(&mut stream);
        script(&mut stream);
        // The client may close its channel first.
        let close = loop {
            match read_frame(&mut stream) {
                AMQPFrame::Method(1, AMQPClass::Channel(_)) => {}
                AMQPFrame::Method(
                    0,
                    AMQPClass::Connection(connection::AMQPMethod::Close(close)),
                ) => break close,
                frame => panic!("expected Connection.Close: {frame:?}"),
            }
        };
        assert_eq!(close.reply_code, 200, "unexpected close: {close:?}");
        send_connection(
            &mut stream,
            connection::AMQPMethod::CloseOk(connection::CloseOk {}),
        );
    });
    (uri, broker)
}

fn handshake(stream: &mut TcpStream) {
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
    read_frame(stream); // StartOk
    send_connection(
        stream,
        connection::AMQPMethod::Tune(connection::Tune {
            channel_max: 1,
            frame_max: 4096,
            heartbeat: 0,
        }),
    );
    read_frame(stream); // TuneOk
    read_frame(stream); // Open
    send_connection(
        stream,
        connection::AMQPMethod::OpenOk(connection::OpenOk {}),
    );
}

fn accept_consumer(stream: &mut TcpStream) {
    assert!(matches!(
        read_frame(stream),
        AMQPFrame::Method(1, AMQPClass::Basic(basic::AMQPMethod::Consume(_)))
    ));
    send(
        stream,
        &AMQPFrame::Method(
            1,
            AMQPClass::Basic(basic::AMQPMethod::ConsumeOk(basic::ConsumeOk {
                consumer_tag: "consumer".into(),
            })),
        ),
    );
}

fn expect_open(stream: &mut TcpStream) {
    let frame = read_frame(stream);
    assert!(
        matches!(
            frame,
            AMQPFrame::Method(1, AMQPClass::Channel(channel::AMQPMethod::Open(_)))
        ),
        "expected Channel.Open: {frame:?}"
    );
}

fn expect_close_ok(stream: &mut TcpStream) {
    let frame = read_frame(stream);
    assert!(
        matches!(
            frame,
            AMQPFrame::Method(1, AMQPClass::Channel(channel::AMQPMethod::CloseOk(_)))
        ),
        "expected Channel.CloseOk: {frame:?}"
    );
}

fn broker_close() -> channel::AMQPMethod {
    channel::AMQPMethod::Close(channel::Close {
        reply_code: 404,
        reply_text: "NOT_FOUND".into(),
        class_id: 50,
        method_id: 10,
    })
}

fn delivery(delivery_tag: u64) -> [AMQPFrame; 3] {
    [
        AMQPFrame::Method(
            1,
            AMQPClass::Basic(basic::AMQPMethod::Deliver(basic::Deliver {
                consumer_tag: "consumer".into(),
                delivery_tag,
                redelivered: false,
                exchange: "".into(),
                routing_key: "queue".into(),
            })),
        ),
        AMQPFrame::Header(
            1,
            AMQPContentHeader {
                class_id: 60,
                body_size: 4,
                properties: BasicProperties::default(),
            },
        ),
        AMQPFrame::Body(1, b"body".to_vec()),
    ]
}

fn send_delivery(stream: &mut TcpStream, delivery_tag: u64) {
    for frame in delivery(delivery_tag) {
        send(stream, &frame);
    }
}

fn send(stream: &mut TcpStream, frame: &AMQPFrame) {
    let bytes = gen_frame(frame)(Vec::new().into()).unwrap().into_inner().0;
    stream.write_all(&bytes).unwrap();
}

fn send_channel(stream: &mut TcpStream, method: channel::AMQPMethod) {
    send(stream, &AMQPFrame::Method(1, AMQPClass::Channel(method)));
}

fn send_connection(stream: &mut TcpStream, method: connection::AMQPMethod) {
    send(stream, &AMQPFrame::Method(0, AMQPClass::Connection(method)));
}

fn read_frame(stream: &mut TcpStream) -> AMQPFrame {
    let mut bytes = vec![0; 7];
    stream.read_exact(&mut bytes).unwrap();
    let size = u32::from_be_bytes(bytes[3..7].try_into().unwrap()) as usize;
    bytes.resize(7 + size + 1, 0);
    stream.read_exact(&mut bytes[7..]).unwrap();
    parse_frame(bytes.as_slice()).unwrap().1
}
