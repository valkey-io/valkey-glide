use std::{io, pin::Pin};

use redis::{PushKind, Value};
use {
    futures::{
        ready,
        task::{self, Poll},
    },
    partial_io::{quickcheck_types::GenWouldBlock, quickcheck_types::PartialWithErrors, PartialOp},
    quickcheck::{quickcheck, Gen},
    tokio::io::{AsyncRead, ReadBuf},
};

mod support;
use crate::support::{block_on_all, encode_value};

#[derive(Clone, Debug)]
struct ArbitraryValue(Value);

impl ::quickcheck::Arbitrary for ArbitraryValue {
    fn arbitrary(g: &mut Gen) -> Self {
        let size = g.size();
        ArbitraryValue(arbitrary_value(g, size))
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        match self.0 {
            Value::Nil | Value::Okay => Box::new(None.into_iter()),
            Value::Int(i) => Box::new(i.shrink().map(Value::Int).map(ArbitraryValue)),
            Value::BulkString(ref xs) => Box::new(
                xs.to_vec()
                    .shrink()
                    .map(|v| Value::BulkString(v.into()))
                    .map(ArbitraryValue),
            ),
            Value::Array(ref xs) | Value::Set(ref xs) => {
                let set = matches!(self.0, Value::Set(_));
                let ys = xs
                    .iter()
                    .map(|x| ArbitraryValue(x.clone()))
                    .collect::<Vec<_>>();
                Box::new(ys.shrink().map(move |xs| {
                    let xs = xs.into_iter().map(|x| x.0).collect();
                    ArbitraryValue(if set {
                        Value::Set(xs)
                    } else {
                        Value::Array(xs)
                    })
                }))
            }
            Value::Map(ref xs) if xs.is_empty() => Box::new(None.into_iter()),
            Value::Map(_) => Box::new(vec![ArbitraryValue(Value::Map(vec![]))].into_iter()),
            Value::Attribute { ref data, .. } => {
                Box::new(vec![ArbitraryValue((**data).clone())].into_iter())
            }
            Value::Push { ref kind, ref data } => {
                let kind = kind.clone();
                let ys = data
                    .iter()
                    .map(|x| ArbitraryValue(x.clone()))
                    .collect::<Vec<_>>();
                Box::new(ys.shrink().map(move |xs| {
                    ArbitraryValue(Value::Push {
                        kind: kind.clone(),
                        data: xs.into_iter().map(|x| x.0).collect(),
                    })
                }))
            }
            Value::SimpleString(ref status) => {
                Box::new(status.shrink().map(Value::SimpleString).map(ArbitraryValue))
            }
            Value::Double(i) => Box::new(i.shrink().map(Value::Double).map(ArbitraryValue)),
            Value::Boolean(i) => Box::new(i.shrink().map(Value::Boolean).map(ArbitraryValue)),
            Value::BigNumber(ref i) => {
                Box::new(vec![ArbitraryValue(Value::BigNumber(i.clone()))].into_iter())
            }
            Value::VerbatimString {
                ref format,
                ref text,
            } => Box::new(
                vec![ArbitraryValue(Value::VerbatimString {
                    format: format.clone(),
                    text: text.clone(),
                })]
                .into_iter(),
            ),
            Value::ServerError(ref s) => {
                Box::new(vec![ArbitraryValue(Value::ServerError(s.clone()))].into_iter())
            }
        }
    }
}

fn arbitrary_value(g: &mut Gen, recursive_size: usize) -> Value {
    use quickcheck::Arbitrary;
    if recursive_size == 0 {
        Value::Nil
    } else {
        match u8::arbitrary(g) % 10 {
            0 => Value::Nil,
            1 => Value::Int(Arbitrary::arbitrary(g)),
            2 => Value::BulkString(Vec::<u8>::arbitrary(g).into()),
            3 => Value::Array(arbitrary_values(g, recursive_size)),
            4 => {
                let size = {
                    let s = g.size();
                    usize::arbitrary(g) % s
                };

                let mut string = String::with_capacity(size);
                for _ in 0..size {
                    let c = char::arbitrary(g);
                    if c.is_ascii_alphabetic() {
                        string.push(c);
                    }
                }

                if string == "OK" {
                    Value::Okay
                } else {
                    Value::SimpleString(string)
                }
            }
            5 => Value::Okay,
            6 => Value::Set(arbitrary_values(g, recursive_size)),
            7 => Value::Map(arbitrary_pairs(g, recursive_size)),
            8 => Value::Attribute {
                attributes: arbitrary_pairs(g, recursive_size),
                data: Box::new(arbitrary_value(g, recursive_size / 2)),
            },
            // Kinds whose name parses back to the same kind.
            9 => Value::Push {
                kind: g
                    .choose(&[
                        PushKind::Message,
                        PushKind::Invalidate,
                        PushKind::Other("custom".to_string()),
                    ])
                    .unwrap()
                    .clone(),
                data: arbitrary_values(g, recursive_size),
            },
            _ => unreachable!(),
        }
    }
}

/// Fewer than `g.size()` values, sharing `recursive_size` between them.
fn arbitrary_values(g: &mut Gen, recursive_size: usize) -> Vec<Value> {
    use quickcheck::Arbitrary;
    let size = {
        let s = g.size();
        usize::arbitrary(g) % s
    };
    (0..size)
        .map(|_| arbitrary_value(g, recursive_size / size))
        .collect()
}

/// [`arbitrary_values`], taken two at a time as key and value.
fn arbitrary_pairs(g: &mut Gen, recursive_size: usize) -> Vec<(Value, Value)> {
    let mut values = arbitrary_values(g, recursive_size).into_iter();
    std::iter::from_fn(|| Some((values.next()?, values.next()?))).collect()
}

struct PartialAsyncRead<R> {
    inner: R,
    ops: Box<dyn Iterator<Item = PartialOp> + Send>,
}

impl<R> AsyncRead for PartialAsyncRead<R>
where
    R: AsyncRead + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.ops.next() {
            Some(PartialOp::Limited(n)) => {
                let len = std::cmp::min(n, buf.remaining());
                buf.initialize_unfilled();
                let mut sub_buf = buf.take(len);
                ready!(Pin::new(&mut self.inner).poll_read(cx, &mut sub_buf))?;
                let filled = sub_buf.filled().len();
                buf.advance(filled);
                Poll::Ready(Ok(()))
            }
            Some(PartialOp::Err(err)) => {
                if err == io::ErrorKind::WouldBlock {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Err(io::Error::new(
                        err,
                        "error during read, generated by partial-io",
                    ))
                    .into()
                }
            }
            Some(PartialOp::Unlimited) | None => Pin::new(&mut self.inner).poll_read(cx, buf),
        }
    }
}

quickcheck! {
    fn partial_io_parse(input: ArbitraryValue, seq: PartialWithErrors<GenWouldBlock>) -> () {

        let mut encoded_input = Vec::new();
        encode_value(&input.0, &mut encoded_input).unwrap();

        let mut reader = &encoded_input[..];
        let mut partial_reader = PartialAsyncRead { inner: &mut reader, ops: Box::new(seq.into_iter()) };
        let mut decoder = combine::stream::Decoder::new();

        let result = block_on_all(redis::parse_redis_value_async(&mut decoder, &mut partial_reader));
        assert!(result.as_ref().is_ok(), "{}", result.unwrap_err());
        assert_eq!(
            result.unwrap(),
            input.0,
        );
    }

    /// The zero-copy `ValueCodec` must decode identically no matter how the
    /// frame bytes are chunked across socket reads (frames straddling reads
    /// must simply wait for more data, consuming nothing).
    fn codec_chunked_parse(input: ArbitraryValue, chunk_sizes: Vec<usize>) -> () {
        use tokio_util::codec::Decoder as _;

        let mut encoded_input = Vec::new();
        encode_value(&input.0, &mut encoded_input).unwrap();

        let mut codec = redis::ValueCodec::default();
        let mut buf = bytes::BytesMut::new();
        let mut decoded = None;
        let mut fed = 0;
        let mut chunks = chunk_sizes.into_iter();

        while fed < encoded_input.len() {
            let n = std::cmp::min(
                chunks.next().unwrap_or(usize::MAX).clamp(1, 4096),
                encoded_input.len() - fed,
            );
            buf.extend_from_slice(&encoded_input[fed..fed + n]);
            fed += n;
            if let Some(item) = codec.decode(&mut buf).unwrap() {
                assert!(decoded.is_none(), "decoded more than one value");
                assert!(fed == encoded_input.len(), "decoded before full frame was fed");
                decoded = Some(item.unwrap());
            }
        }
        assert_eq!(decoded.expect("no value decoded"), input.0);
        assert!(buf.is_empty(), "codec left unconsumed bytes");
        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
    }
}
