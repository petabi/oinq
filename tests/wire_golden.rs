//! Literal fixtures for the generic wire format shipped in 0.13.1.
#![allow(clippy::unwrap_used)]
use serde::Serialize;

fn encoded<T: Serialize>(value: T) -> Vec<u8> {
    bincode::serde::encode_to_vec(value, bincode::config::standard()).unwrap()
}

#[tokio::test]
async fn golden_bodies_and_frames() {
    #[derive(Serialize)]
    struct Body {
        id: u32,
        name: &'static str,
    }
    let fixtures = [
        (Vec::new(), vec![0, 0, 0, 0]),
        (b"raw".to_vec(), vec![0, 0, 0, 3, b'r', b'a', b'w']),
        (encoded(1000u32), vec![0, 0, 0, 3, 251, 232, 3]),
        (
            encoded(Body { id: 99, name: "ab" }),
            vec![0, 0, 0, 4, 99, 2, b'a', b'b'],
        ),
        (
            encoded(Ok::<_, &str>("hi")),
            vec![0, 0, 0, 4, 0, 2, b'h', b'i'],
        ),
        (
            encoded(Err::<(), _>("fail")),
            vec![0, 0, 0, 6, 1, 4, b'f', b'a', b'i', b'l'],
        ),
    ];
    for (payload, expected) in fixtures {
        let mut wire = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        wire.extend(payload);
        assert_eq!(wire, expected);
        let mut writer =
            oinq::frame::FramedWriter::new(Vec::new(), oinq::frame::FrameLimit::new(64).unwrap());
        writer.start_raw(&wire[4..]).unwrap();
        writer.flush().await.unwrap();
        assert_eq!(writer.into_inner(), expected);
    }
    let mut request = 0x1234_5678u32.to_le_bytes().to_vec();
    request.extend(encoded(1000u32));
    assert_eq!(request, [0x78, 0x56, 0x34, 0x12, 251, 232, 3]);
    assert_eq!(
        oinq::request::parse_args::<u32>(&request[4..]).unwrap(),
        1000
    );
}

// A custom serializer can use 128-bit primitives directly; preserving the
// generic Serde API requires the replacement codec to handle these methods.
#[tokio::test]
async fn custom_serde_128_bit_wire_compatibility() {
    use serde::{Deserialize, Deserializer, Serializer};

    #[derive(Debug, PartialEq)]
    struct Custom(i128);
    impl Serialize for Custom {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_i128(self.0)
        }
    }
    impl<'de> Deserialize<'de> for Custom {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            i128::deserialize(deserializer).map(Self)
        }
    }

    let value = Custom(-128);
    let fixture = [251, 255, 0];
    assert_eq!(encoded(&value), fixture);
    assert_eq!(
        oinq::request::parse_args::<Custom>(&fixture).unwrap(),
        value
    );
    let mut writer =
        oinq::frame::FramedWriter::new(Vec::new(), oinq::frame::FrameLimit::new(64).unwrap());
    writer.start(&value).unwrap();
    writer.flush().await.unwrap();
    assert_eq!(writer.into_inner(), [0, 0, 0, 3, 251, 255, 0]);
}

#[path = "../src/test.rs"]
mod test;

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
enum Choice<'a> {
    Empty,
    Data {
        signed: i32,
        numbers: Vec<u16>,
        text: &'a str,
    },
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn actual_paths_exchange_literal_bincode_fixtures() {
    use oinq::{
        frame::{self, FrameLimit, FramedReader, FramedWriter},
        message,
    };
    let _lock = test::TOKEN.lock().await;
    let mut channel = test::channel().await;
    let value = Choice::Data {
        signed: -128,
        numbers: vec![1, 251, 1000],
        text: "hi",
    };
    let fixture = [
        1, 251, 255, 0, 3, 1, 251, 251, 0, 251, 232, 3, 2, b'h', b'i',
    ];
    assert_eq!(encoded(&value), fixture);
    assert_eq!(
        oinq::request::parse_args::<Choice<'_>>(&fixture).unwrap(),
        value
    );
    let mut with_tail = fixture.to_vec();
    with_tail.push(42);
    assert_eq!(
        oinq::request::parse_args::<Choice<'_>>(&with_tail).unwrap(),
        value
    );
    let limit = FrameLimit::new(128).unwrap();
    let mut writer = FramedWriter::new(Vec::new(), limit);
    writer.start(&value).unwrap();
    writer.flush().await.unwrap();
    let wire = writer.into_inner();
    assert_eq!(&wire[..4], &[0, 0, 0, 15]);
    assert_eq!(&wire[4..], fixture);
    let (old, used): (Choice<'_>, _) =
        bincode::serde::borrow_decode_from_slice(&wire[4..], bincode::config::standard()).unwrap();
    assert_eq!(old, value);
    assert_eq!(used, fixture.len());
    let mut reader = FramedReader::new(wire.as_slice(), limit);
    let frame = reader.read().await.unwrap().unwrap();
    assert_eq!(frame.decode_strict::<Choice<'_>>().unwrap(), value);
    let mut wire_with_tail = vec![0, 0, 0, 16];
    wire_with_tail.extend_from_slice(&with_tail);
    let mut reader = FramedReader::new(wire_with_tail.as_slice(), limit);
    let frame = reader.read().await.unwrap().unwrap();
    assert_eq!(frame.decode::<Choice<'_>>().unwrap(), value);
    assert!(frame.decode_strict::<Choice<'_>>().is_err());

    let mut buf = Vec::new();
    message::send_request(&mut channel.server.send, &mut buf, 0x1234_5678u32, &value)
        .await
        .unwrap();
    frame::recv_raw(&mut channel.client.recv, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf[..4], &[0x78, 0x56, 0x34, 0x12]);
    assert_eq!(&buf[4..], fixture);
    frame::send_raw(&mut channel.server.send, &with_tail)
        .await
        .unwrap();
    let received: Choice<'_> = frame::recv(&mut channel.client.recv, &mut buf)
        .await
        .unwrap();
    assert_eq!(received, value);
    frame::send(&mut channel.server.send, &mut buf, &value)
        .await
        .unwrap();
    frame::recv_raw(&mut channel.client.recv, &mut buf)
        .await
        .unwrap();
    assert_eq!(buf, fixture);
    let (old, _): (Choice<'_>, _) =
        bincode::serde::borrow_decode_from_slice(&buf, bincode::config::standard()).unwrap();
    assert_eq!(old, value);

    message::send_ok(&mut channel.server.send, &mut buf, "hi")
        .await
        .unwrap();
    frame::recv_raw(&mut channel.client.recv, &mut buf)
        .await
        .unwrap();
    assert_eq!(buf, [0, 2, b'h', b'i']);
    let (old, _): (Result<&str, &str>, _) =
        bincode::serde::borrow_decode_from_slice(&buf, bincode::config::standard()).unwrap();
    assert_eq!(old, Ok("hi"));
    message::send_err(&mut channel.server.send, &mut buf, "fail")
        .await
        .unwrap();
    frame::recv_raw(&mut channel.client.recv, &mut buf)
        .await
        .unwrap();
    assert_eq!(buf, [1, 4, b'f', b'a', b'i', b'l']);
    let (old, _): (Result<&str, &str>, _) =
        bincode::serde::borrow_decode_from_slice(&buf, bincode::config::standard()).unwrap();
    assert_eq!(old, Err("fail"));
    for (body, expected) in [
        (&[0, 2, b'h', b'i'][..], Ok("hi")),
        (&[1, 4, b'f', b'a', b'i', b'l'][..], Err("fail")),
    ] {
        frame::send_raw(&mut channel.server.send, body)
            .await
            .unwrap();
        let got: Result<&str, &str> = frame::recv(&mut channel.client.recv, &mut buf)
            .await
            .unwrap();
        assert_eq!(got, expected);
        let mut wire = vec![0, 0, 0, u8::try_from(body.len()).unwrap()];
        wire.extend_from_slice(body);
        let mut reader = FramedReader::new(wire.as_slice(), limit);
        let frame = reader.read().await.unwrap().unwrap();
        assert_eq!(
            frame.decode_strict::<Result<&str, &str>>().unwrap(),
            expected
        );
        let mut writer = FramedWriter::new(Vec::new(), limit);
        writer.start(expected).unwrap();
        writer.flush().await.unwrap();
        assert_eq!(writer.into_inner(), wire);
    }
}

#[tokio::test]
#[allow(clippy::items_after_statements)]
async fn serde_primitives_and_custom_callbacks_match_bincode() {
    use serde::{Deserialize, Deserializer, Serializer, de::Visitor, ser::SerializeSeq};
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Values {
        signed: i128,
        unsigned: u128,
        character: char,
        bytes: Vec<u8>,
    }
    let value = Values {
        signed: i128::MIN,
        unsigned: u128::MAX,
        character: '🦀',
        bytes: vec![0, 250, 251, 255],
    };
    let old = encoded(&value);
    let mut writer =
        oinq::frame::FramedWriter::new(Vec::new(), oinq::frame::FrameLimit::new(256).unwrap());
    writer.start(&value).unwrap();
    writer.flush().await.unwrap();
    let wire = writer.into_inner();
    assert_eq!(&wire[4..], old);
    assert_eq!(oinq::request::parse_args::<Values>(&old).unwrap(), value);
    let (decoded, _): (Values, _) =
        bincode::serde::borrow_decode_from_slice(&wire[4..], bincode::config::standard()).unwrap();
    assert_eq!(decoded, value);

    struct UnknownLength;
    impl Serialize for UnknownLength {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_seq(None)?.end()
        }
    }
    assert!(bincode::serde::encode_to_vec(UnknownLength, bincode::config::standard()).is_err());
    let mut writer =
        oinq::frame::FramedWriter::new(Vec::<u8>::new(), oinq::frame::FrameLimit::new(64).unwrap());
    assert!(writer.start(UnknownLength).is_err());
    struct Any;
    impl<'de> Deserialize<'de> for Any {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct AnyVisitor;
            impl Visitor<'_> for AnyVisitor {
                type Value = Any;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any value")
                }
            }
            deserializer.deserialize_any(AnyVisitor)
        }
    }
    assert!(
        bincode::serde::borrow_decode_from_slice::<Any, _>(&[1], bincode::config::standard())
            .is_err()
    );
    assert!(oinq::request::parse_args::<Any>(&[1]).is_err());
}
