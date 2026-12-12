//! Serde adapter over wincode's bincode-compatible variable integer encoding.
use std::io::Write;

use serde::{Deserialize, Serialize, de::DeserializeSeed};
use wincode::{
    config::Configuration,
    int_encoding::{LittleEndian, VarInt},
    io::{WriteResult, Writer},
    len::BincodeLen,
};

type Config = Configuration<true, { usize::MAX }, BincodeLen, LittleEndian, VarInt>;

struct IoWriter<W>(W);
impl<W: Write> Writer for IoWriter<W> {
    type Trusted<'a>
        = &'a mut Self
    where
        Self: 'a;
    fn write(&mut self, bytes: &[u8]) -> WriteResult<()> {
        self.0.write_all(bytes).map_err(Into::into)
    }
    unsafe fn as_trusted_for(&mut self, _: usize) -> WriteResult<Self::Trusted<'_>> {
        Ok(self)
    }
}

pub(crate) fn encode<T: Serialize, W: Write>(
    value: T,
    writer: W,
) -> Result<(), serde_wincode::EncodeError> {
    value.serialize(serde_wincode::Serializer::<_, Config>::new(IoWriter(
        writer,
    )))
}

pub(crate) fn decode_seed<'de, S: DeserializeSeed<'de>>(
    bytes: &'de [u8],
    seed: S,
) -> Result<(S::Value, usize), serde_wincode::DecodeError> {
    let mut remaining = bytes;
    let value = seed.deserialize(serde_wincode::Deserializer::<_, Config>::new(
        &mut remaining,
    ))?;
    Ok((value, bytes.len() - remaining.len()))
}
pub(crate) fn decode<'de, T: Deserialize<'de>>(
    bytes: &'de [u8],
) -> Result<(T, usize), serde_wincode::DecodeError> {
    decode_seed(bytes, std::marker::PhantomData::<T>)
}
