//! Owned, bounded framing for Tokio I/O.
use std::{
    fmt, io, mem,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum encoded payload length, excluding the four-byte header.
/// Protocol implementations choose their own limits. Zero is valid.
///
/// This limit also supplies the allocation budget for [`Frame::decode`] and
/// [`Frame::decode_strict`]. Allow for in-memory collection sizes as well as
/// encoded payload sizes when selecting it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameLimit(u32);

impl FrameLimit {
    /// Checks that a payload limit fits the wire's `u32` length field.
    ///
    /// # Errors
    /// Returns [`FrameError::InvalidLimit`] above `u32::MAX`.
    pub fn new(bytes: usize) -> Result<Self, FrameError> {
        u32::try_from(bytes)
            .map(Self)
            .map_err(|_| FrameError::InvalidLimit)
    }

    /// Returns the payload limit in bytes.
    #[must_use]
    pub fn get(self) -> usize {
        self.0 as usize
    }

    fn check(self, length: usize) -> Result<u32, FrameError> {
        if length > self.get() {
            return Err(FrameError::TooLarge {
                length,
                limit: self,
            });
        }
        u32::try_from(length).map_err(|_| FrameError::InvalidLimit)
    }
}

/// Which part of a frame ended prematurely.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramePart {
    /// The four-byte length header.
    Header,
    /// The declared encoded payload.
    Payload,
}

/// Framing, codec, or transport failure. Transport errors retain their source.
#[derive(Debug)]
pub enum FrameError {
    /// A configured limit cannot be represented on the wire.
    InvalidLimit,
    /// An incoming or outgoing encoded payload exceeds the configured limit.
    /// For capped serialization, `length` is a lower bound on the encoded size.
    TooLarge { length: usize, limit: FrameLimit },
    /// Clean transport EOF within a frame, with progress in the indicated part.
    Truncated {
        part: FramePart,
        received: usize,
        expected: usize,
    },
    /// An original transport error, preserved without converting it to EOF.
    Io(io::Error),
    /// Serialization failed before transmission.
    Encode(serde_wincode::EncodeError),
    /// Deserialization failed or exceeded its allocation budget.
    Decode(serde_wincode::DecodeError),
    /// Strict decoding left unconsumed payload bytes.
    TrailingBytes { consumed: usize, length: usize },
    /// A frame is in progress and cannot be replaced.
    Pending,
    /// A shared receive-buffer budget cannot satisfy a reservation.
    BudgetExhausted { requested: usize, available: usize },
    /// An earlier I/O or framing error made further operations unsafe.
    Poisoned,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLimit => f.write_str("frame limit exceeds u32::MAX"),
            Self::TooLarge { length, limit } => {
                write!(f, "payload length {length} exceeds {}", limit.get())
            }
            Self::Truncated {
                part,
                received,
                expected,
            } => write!(f, "truncated {part:?}: {received} of {expected} bytes"),
            Self::Io(e) => write!(f, "frame I/O: {e}"),
            Self::Encode(e) => write!(f, "frame encoding: {e}"),
            Self::Decode(e) => write!(f, "frame decoding: {e}"),
            Self::TrailingBytes { consumed, length } => {
                write!(f, "decoded {consumed} of {length} bytes")
            }
            Self::Pending => f.write_str("a frame is already pending"),
            Self::BudgetExhausted {
                requested,
                available,
            } => write!(
                f,
                "receive-buffer budget exhausted: requested {requested} bytes with {available} available"
            ),
            Self::Poisoned => f.write_str("framing alignment was lost"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Encode(e) => Some(e),
            Self::Decode(e) => Some(e),
            _ => None,
        }
    }
}

/// A shared byte budget for receive-buffer capacity across framed readers.
///
/// A budget bounds the combined capacity of payload buffers owned by opted-in
/// [`FramedReader`]s, frames they return, and [`BudgetedBuffer`]s callers retain.
/// Create one budget and pass it to each reader with [`FramedReader::with_budget`]
/// Readers created with [`FramedReader::new`] do not use a shared budget and
/// retain their previous behavior.
///
/// Readers reserve capacity before allocating or growing a payload buffer, after
/// checking the per-frame [`FrameLimit`]. If the remaining budget cannot satisfy
/// a reservation, [`FramedReader::read`] returns [`FrameError::BudgetExhausted`]
/// immediately instead of waiting for another reader to release capacity. A
/// reservation that exactly matches the remaining budget is accepted.
///
/// Reservations are released when the accounted buffer is released: when a
/// returned [`Frame`] is dropped or converted with [`Frame::into_bytes`], when a
/// [`BudgetedBuffer`] is dropped or converted with
/// [`BudgetedBuffer::into_vec`], when a reader is dropped, or when its retained
/// buffer is replaced through [`FramedReader::recycle`]. Use
/// [`Frame::into_budgeted_bytes`] to retain ownership without ending the
/// reservation early; converting a budgeted frame with [`Frame::into_bytes`]
/// releases the reservation, so a later `recycle` has to reserve it again.
#[derive(Clone, Debug)]
pub struct FrameBudget {
    inner: Arc<BudgetInner>,
}

#[derive(Debug)]
struct BudgetInner {
    limit: usize,
    used: Mutex<usize>,
}

impl FrameBudget {
    /// Creates a budget that permits at most `bytes` of accounted buffer
    /// capacity. A zero-byte budget permits zero-length payloads but no larger
    /// buffer.
    #[must_use]
    pub fn new(bytes: usize) -> Self {
        Self {
            inner: Arc::new(BudgetInner {
                limit: bytes,
                used: Mutex::new(0),
            }),
        }
    }

    /// Returns the configured capacity limit in bytes.
    #[must_use]
    pub fn limit(&self) -> usize {
        self.inner.limit
    }

    /// Returns the capacity currently accounted to this budget in bytes.
    #[must_use]
    pub fn used(&self) -> usize {
        *self.lock_used()
    }

    /// Returns the capacity that can still be reserved in bytes.
    #[must_use]
    pub fn available(&self) -> usize {
        self.inner.limit.saturating_sub(self.used())
    }

    fn lock_used(&self) -> std::sync::MutexGuard<'_, usize> {
        self.inner
            .used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn try_reserve(&self, bytes: usize) -> Result<Reservation, FrameError> {
        let mut used = self.lock_used();
        let available = self.inner.limit.saturating_sub(*used);
        if bytes > available {
            return Err(FrameError::BudgetExhausted {
                requested: bytes,
                available,
            });
        }
        *used += bytes;
        Ok(Reservation {
            budget: self.clone(),
            bytes,
        })
    }
}

impl From<&FrameBudget> for FrameBudget {
    fn from(budget: &FrameBudget) -> Self {
        budget.clone()
    }
}

impl PartialEq for FrameBudget {
    fn eq(&self, other: &Self) -> bool {
        self.same_as(other)
    }
}

impl Eq for FrameBudget {}

#[derive(Debug)]
struct Reservation {
    budget: FrameBudget,
    bytes: usize,
}

impl Reservation {
    fn try_grow(&mut self, additional: usize) -> Result<(), FrameError> {
        if additional == 0 {
            return Ok(());
        }
        let mut used = self.budget.lock_used();
        let available = self.budget.inner.limit.saturating_sub(*used);
        if additional > available {
            return Err(FrameError::BudgetExhausted {
                requested: additional,
                available,
            });
        }
        *used += additional;
        self.bytes += additional;
        Ok(())
    }

    fn try_set_capacity(&mut self, bytes: usize) -> Result<(), FrameError> {
        let mut used = self.budget.lock_used();
        let base = used.saturating_sub(self.bytes);
        let available = self.budget.inner.limit.saturating_sub(base);
        if bytes > available {
            return Err(FrameError::BudgetExhausted {
                requested: bytes,
                available,
            });
        }
        *used = base + bytes;
        self.bytes = bytes;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            let mut used = self.budget.lock_used();
            *used = used.saturating_sub(self.bytes);
        }
    }
}

/// A payload allocation whose retained capacity is accounted to a shared
/// [`FrameBudget`] until the buffer is released.
///
/// Obtain one from a budgeted [`Frame`] with [`Frame::into_budgeted_bytes`] or
/// [`FramedReader::recycle`] to reuse it without releasing the reservation
/// between the frame and reader.
#[derive(Debug)]
pub struct BudgetedBuffer {
    bytes: Vec<u8>,
    reservation: Option<Reservation>,
}

impl BudgetedBuffer {
    /// Returns the initialized payload bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the initialized payload length.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns whether the payload contains no initialized bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Returns the allocated capacity, which is what the budget accounts.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    /// Returns whether this buffer currently holds a reservation.
    #[must_use]
    pub fn is_budgeted(&self) -> bool {
        self.reservation.is_some()
    }

    /// Returns the budget that accounts this buffer, if any.
    #[must_use]
    pub fn budget(&self) -> Option<&FrameBudget> {
        self.reservation
            .as_ref()
            .map(|reservation| &reservation.budget)
    }

    /// Converts the buffer into an unaccounted `Vec`, releasing its reservation.
    ///
    /// Use this only when the caller no longer needs the budget to cover the
    /// allocation. To keep ownership while retaining accounting, keep the
    /// [`BudgetedBuffer`] itself.
    #[must_use]
    pub fn into_vec(mut self) -> Vec<u8> {
        self.reservation = None;
        mem::take(&mut self.bytes)
    }
}

impl AsRef<[u8]> for BudgetedBuffer {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl std::ops::Deref for BudgetedBuffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_bytes()
    }
}

impl From<Vec<u8>> for BudgetedBuffer {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            reservation: None,
        }
    }
}

impl From<BudgetedBuffer> for Vec<u8> {
    fn from(buffer: BudgetedBuffer) -> Self {
        buffer.into_vec()
    }
}

/// An owned payload. Decoded values may borrow from this frame.
/// Return a budgeted reader's allocation with [`Self::into_budgeted_bytes`] and
/// [`FramedReader::recycle`] to reuse it without releasing the reservation.
/// [`Self::into_bytes`] releases any reservation before the caller recycles the
/// bare `Vec`. Subsequent reads never overwrite a live frame.
#[derive(Debug)]
pub struct Frame {
    bytes: Vec<u8>,
    limit: FrameLimit,
    reservation: Option<Reservation>,
}

impl Frame {
    /// Returns the encoded payload without its header.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the allocated payload capacity, which is what a shared budget
    /// accounts while this frame owns the allocation.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    /// Returns whether this frame holds a shared-budget reservation.
    #[must_use]
    pub fn is_budgeted(&self) -> bool {
        self.reservation.is_some()
    }

    /// Returns the shared budget accounting this frame's allocation, if any.
    #[must_use]
    pub fn budget(&self) -> Option<&FrameBudget> {
        self.reservation
            .as_ref()
            .map(|reservation| &reservation.budget)
    }
    /// Transfers the payload allocation to the caller as an unaccounted `Vec`.
    ///
    /// If this frame came from a reader using a shared [`FrameBudget`], this
    /// releases the buffer's reservation when the frame is consumed. Use
    /// [`Self::into_budgeted_bytes`] instead when the caller needs to retain the
    /// allocation without ending its accounting.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        self.reservation = None;
        mem::take(&mut self.bytes)
    }

    /// Transfers the payload allocation while retaining any shared-budget
    /// accounting associated with its capacity.
    ///
    /// The returned [`BudgetedBuffer`] keeps the reservation alive until it is
    /// dropped, converted with [`BudgetedBuffer::into_vec`], or recycled into a
    /// reader. A frame from a reader without a shared budget yields an
    /// unaccounted buffer.
    #[must_use]
    pub fn into_budgeted_bytes(mut self) -> BudgetedBuffer {
        let bytes = mem::take(&mut self.bytes);
        let reservation = self.reservation.take();
        BudgetedBuffer { bytes, reservation }
    }

    /// Decodes a prefix using wincode Serde encoding with bincode 2-compatible variable-width integers.
    ///
    /// Trailing payload bytes are permitted. Use [`Self::decode_strict`] to
    /// require whole-frame decoding. The decoded value may borrow from this frame.
    ///
    /// The configured frame budget also bounds collection allocation claims.
    /// It charges collection elements and string/byte storage, including nested
    /// collections, and hides untrusted collection size hints.
    /// This conservative accounting includes in-memory element sizes and may
    /// reject collections whose memory representation exceeds their wire size.
    /// Custom `Deserialize` implementations remain responsible for their own allocations.
    /// Decode failures leave the reader aligned for subsequent frames.
    /// # Errors
    /// Returns a decoding error for invalid or over-budget data.
    pub fn decode<'a, T: Deserialize<'a>>(&'a self) -> Result<T, FrameError> {
        self.decode_inner().map(|(value, _)| value)
    }
    /// Decodes exactly one value and rejects trailing payload bytes.
    ///
    /// Uses the same encoding, borrowing rules, and allocation budget as
    /// [`Self::decode`]. Decode failures leave the reader aligned for subsequent frames.
    /// # Errors
    /// Returns a decoding error or [`FrameError::TrailingBytes`].
    pub fn decode_strict<'a, T: Deserialize<'a>>(&'a self) -> Result<T, FrameError> {
        let (value, consumed) = self.decode_inner()?;
        if consumed != self.bytes.len() {
            return Err(FrameError::TrailingBytes {
                consumed,
                length: self.bytes.len(),
            });
        }
        Ok(value)
    }
    fn decode_inner<'a, T: Deserialize<'a>>(&'a self) -> Result<(T, usize), FrameError> {
        super::decode::decode(&self.bytes, self.limit.get()).map_err(FrameError::Decode)
    }
}

impl From<Frame> for BudgetedBuffer {
    fn from(frame: Frame) -> Self {
        frame.into_budgeted_bytes()
    }
}

/// Owns an I/O reader and retains partial header/payload offsets across cancellation.
/// Cancelling `read` preserves framing state; it does not abort an application exchange.
/// Errors poison the reader; clean EOF is repeatable. Dropping this object drops
/// its I/O object. Generic Tokio I/O alone cannot guarantee a QUIC reset.
#[derive(Debug)]
pub struct FramedReader<R> {
    io: R,
    limit: FrameLimit,
    header: [u8; 4],
    header_pos: usize,
    payload: Vec<u8>,
    payload_pos: usize,
    budget: Option<FrameBudget>,
    reservation: Option<Reservation>,
    poisoned: bool,
    eof: bool,
}

impl<R> FramedReader<R> {
    /// Takes ownership of the I/O object with a required payload limit.
    pub fn new(io: R, limit: FrameLimit) -> Self {
        Self {
            io,
            limit,
            header: [0; 4],
            header_pos: 0,
            payload: Vec::new(),
            payload_pos: 0,
            budget: None,
            reservation: None,
            poisoned: false,
            eof: false,
        }
    }

    /// Takes ownership of the I/O object with a required payload limit and opts
    /// this reader into a shared receive-buffer [`FrameBudget`].
    ///
    /// Pass the same budget to multiple readers to bound their combined
    /// accounted payload-buffer capacity. A reader created with [`Self::new`]
    /// does not use a shared budget.
    pub fn with_budget(io: R, limit: FrameLimit, budget: impl Into<FrameBudget>) -> Self {
        let mut reader = Self::new(io, limit);
        reader.budget = Some(budget.into());
        reader
    }

    fn reserve_payload(&mut self, length: usize) -> Result<(), FrameError> {
        let Some(budget) = self.budget.clone() else {
            return Ok(());
        };
        let capacity = self.payload.capacity();
        if length <= capacity {
            return Ok(());
        }
        let additional = length - capacity;
        match self.reservation.as_mut() {
            Some(reservation) => reservation.try_grow(additional)?,
            None => self.reservation = Some(budget.try_reserve(length)?),
        }
        if self
            .payload
            .try_reserve_exact(length.saturating_sub(self.payload.len()))
            .is_err()
        {
            self.payload = Vec::new();
            self.reservation = None;
            return Err(FrameError::Io(io::ErrorKind::OutOfMemory.into()));
        }
        let allocated = self.payload.capacity();
        if allocated > length {
            let extra = allocated - length;
            let result = self
                .reservation
                .as_mut()
                .map_or(Ok(()), |reservation| reservation.try_grow(extra));
            if let Err(e) = result {
                self.payload = Vec::new();
                self.reservation = None;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Supplies a spare allocation for future frames. May be called only between frames.
    ///
    /// Pass a budgeted reader's [`Frame::into_budgeted_bytes`] result (or the
    /// [`Frame`] itself) to reuse its buffer without releasing the reservation
    /// first. Use [`Frame::into_bytes`] only for an unshared reader: it returns
    /// a bare `Vec` whose capacity must be reserved again, so a concurrent
    /// reader can take the capacity first and make this call return
    /// [`FrameError::BudgetExhausted`]. A [`BudgetedBuffer`] transfers its
    /// reservation to this reader without first releasing it when the buffer
    /// belongs to the same shared budget. A plain `Vec` is accounted by its
    /// capacity when this reader uses a shared budget. Without recycling, each
    /// successful read transfers its allocation to the returned frame and the
    /// next read allocates a new buffer.
    /// # Errors
    /// Returns `Pending` during a read, `Poisoned` after an error, or
    /// `BudgetExhausted` when a shared budget cannot account the new buffer.
    pub fn recycle(&mut self, buffer: impl Into<BudgetedBuffer>) -> Result<(), FrameError> {
        if self.poisoned {
            return Err(FrameError::Poisoned);
        }
        if self.header_pos != 0 {
            return Err(FrameError::Pending);
        }
        let mut buffer = buffer.into();
        let capacity = buffer.bytes.capacity();
        let incoming = buffer.reservation.take();
        // Free the displaced allocation before its charge becomes available,
        // and keep an incoming reservation charged until its allocation is
        // either re-accounted or freed.
        let displaced = mem::take(&mut self.payload);
        let held = self.reservation.take();

        let Some(budget) = self.budget.clone() else {
            drop(displaced);
            drop(held);
            self.payload = buffer.bytes;
            drop(incoming);
            return Ok(());
        };

        match incoming {
            Some(mut existing) if existing.budget.same_as(&budget) => {
                drop(displaced);
                drop(held);
                if existing.bytes != capacity {
                    if let Err(e) = existing.try_set_capacity(capacity) {
                        drop(buffer.bytes);
                        return Err(e);
                    }
                }
                self.payload = buffer.bytes;
                self.reservation = Some(existing);
            }
            incoming => {
                if capacity == 0 {
                    drop(displaced);
                    drop(held);
                    self.payload = buffer.bytes;
                    self.reservation = None;
                    drop(incoming);
                } else if let Some(mut current) = held {
                    drop(displaced);
                    if let Err(e) = current.try_set_capacity(capacity) {
                        drop(buffer.bytes);
                        drop(incoming);
                        return Err(e);
                    }
                    self.payload = buffer.bytes;
                    self.reservation = Some(current);
                    drop(incoming);
                } else {
                    let reservation = match budget.try_reserve(capacity) {
                        Ok(reservation) => reservation,
                        Err(e) => {
                            drop(buffer.bytes);
                            drop(incoming);
                            return Err(e);
                        }
                    };
                    drop(displaced);
                    self.payload = buffer.bytes;
                    self.reservation = Some(reservation);
                    drop(incoming);
                }
            }
        }
        // Retain initialized bytes so the next resize only zeroes any growth.
        Ok(())
    }
    /// Releases the I/O object. Any retained partial frame state is discarded.
    pub fn into_inner(self) -> R {
        self.io
    }
}

impl<R: AsyncRead + Unpin> FramedReader<R> {
    /// Reads a frame, or `None` only for EOF before any new header byte.
    ///
    /// Safe to cancel and call again on the retained reader: partial header and
    /// payload offsets are preserved. The returned frame owns its bytes and may
    /// outlive subsequent reads.
    /// # Errors
    /// EOF within a frame is `Truncated`; transport errors retain their `io::Error`.
    /// Oversized declarations fail before resizing the payload buffer. When this
    /// reader uses a shared [`FrameBudget`], the per-frame limit is checked first
    /// and the required buffer capacity is reserved before allocation or growth;
    /// insufficient shared capacity returns [`FrameError::BudgetExhausted`]
    /// immediately. All these errors poison the reader to prevent restarting a
    /// partially consumed frame.
    pub async fn read(&mut self) -> Result<Option<Frame>, FrameError> {
        if self.poisoned {
            return Err(FrameError::Poisoned);
        }
        if self.eof {
            return Ok(None);
        }
        while self.header_pos < 4 {
            match self.io.read(&mut self.header[self.header_pos..]).await {
                Ok(0) if self.header_pos == 0 => {
                    self.eof = true;
                    return Ok(None);
                }
                Ok(0) => {
                    self.poisoned = true;
                    return Err(FrameError::Truncated {
                        part: FramePart::Header,
                        received: self.header_pos,
                        expected: 4,
                    });
                }
                Ok(n) => self.header_pos += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.poisoned = true;
                    return Err(FrameError::Io(e));
                }
            }
        }
        let length = u32::from_be_bytes(self.header) as usize;
        if let Err(e) = self.limit.check(length) {
            self.poisoned = true;
            return Err(e);
        }
        if let Err(e) = self.reserve_payload(length) {
            self.poisoned = true;
            return Err(e);
        }
        self.payload.resize(length, 0);
        while self.payload_pos < length {
            match self.io.read(&mut self.payload[self.payload_pos..]).await {
                Ok(0) => {
                    self.poisoned = true;
                    return Err(FrameError::Truncated {
                        part: FramePart::Payload,
                        received: self.payload_pos,
                        expected: length,
                    });
                }
                Ok(n) => self.payload_pos += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.poisoned = true;
                    return Err(FrameError::Io(e));
                }
            }
        }
        self.header_pos = 0;
        self.payload_pos = 0;
        Ok(Some(Frame {
            bytes: mem::take(&mut self.payload),
            limit: self.limit,
            reservation: self.reservation.take(),
        }))
    }
}

/// Owns an I/O writer and one reusable payload buffer.
/// Prepare with `start_raw` or `start`, then transmit with `flush`. Cancellation
/// retains the same pending bytes and offsets; resume with `flush`. A pending
/// frame cannot be replaced, even by an identical value. Cancellation does not
/// abort an application exchange. Dropping this object drops its I/O object;
/// generic Tokio I/O alone cannot promise a QUIC reset.
#[derive(Debug)]
pub struct FramedWriter<W> {
    io: W,
    limit: FrameLimit,
    payload: Vec<u8>,
    header: [u8; 4],
    header_pos: usize,
    payload_pos: usize,
    pending: bool,
    poisoned: bool,
}

impl<W> FramedWriter<W> {
    /// Takes ownership of the I/O object with a required payload limit.
    pub fn new(io: W, limit: FrameLimit) -> Self {
        Self {
            io,
            limit,
            payload: Vec::new(),
            header: [0; 4],
            header_pos: 0,
            payload_pos: 0,
            pending: false,
            poisoned: false,
        }
    }
    fn ready(&self) -> Result<(), FrameError> {
        if self.poisoned {
            Err(FrameError::Poisoned)
        } else if self.pending {
            Err(FrameError::Pending)
        } else {
            Ok(())
        }
    }
    /// Copies a raw payload into the retained buffer without transmitting bytes.
    /// # Errors
    /// Returns `TooLarge`, `Pending`, or `Poisoned` without writing a header.
    pub fn start_raw(&mut self, bytes: &[u8]) -> Result<(), FrameError> {
        self.ready()?;
        let length = self.limit.check(bytes.len())?;
        self.payload.clear();
        self.payload.extend_from_slice(bytes);
        self.header = length.to_be_bytes();
        self.pending = true;
        Ok(())
    }
    /// Serializes into a capped, reusable buffer without transmitting bytes.
    ///
    /// Uses wincode's Serde adapter with bincode 2-compatible little-endian variable-width integers.
    /// # Errors
    /// Serialization and size errors write no header and leave the writer reusable.
    /// Returns `Pending` if a prior frame still needs to be flushed.
    pub fn start<T: Serialize>(&mut self, value: T) -> Result<(), FrameError> {
        self.ready()?;
        self.payload.clear();
        let mut capped = Capped {
            bytes: &mut self.payload,
            limit: self.limit.get(),
            exceeded: false,
        };
        let result = crate::codec::encode(value, &mut capped);
        if capped.exceeded {
            return Err(FrameError::TooLarge {
                length: self.limit.get().saturating_add(1),
                limit: self.limit,
            });
        }
        result.map_err(FrameError::Encode)?;
        self.header = self.limit.check(self.payload.len())?.to_be_bytes();
        self.pending = true;
        Ok(())
    }
    /// Whether a prepared frame still needs transmission or flushing.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending
    }
    /// Releases the I/O object, discarding any pending frame state.
    pub fn into_inner(self) -> W {
        self.io
    }
}

impl<W: AsyncWrite + Unpin> FramedWriter<W> {
    /// Completes the pending frame and flushes the underlying I/O object.
    /// Safe to cancel and call again on the retained writer.
    /// # Errors
    /// I/O errors (including write zero) poison the writer. The original error
    /// is retained, and subsequent operations return `Poisoned`.
    pub async fn flush(&mut self) -> Result<(), FrameError> {
        if self.poisoned {
            return Err(FrameError::Poisoned);
        }
        let result = self.flush_inner().await;
        if result.is_err() {
            self.poisoned = true;
        }
        result.map_err(FrameError::Io)
    }
    async fn flush_inner(&mut self) -> io::Result<()> {
        if self.pending {
            while self.header_pos < 4 {
                match self.io.write(&self.header[self.header_pos..]).await {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => self.header_pos += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            while self.payload_pos < self.payload.len() {
                match self.io.write(&self.payload[self.payload_pos..]).await {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => self.payload_pos += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.io.flush().await?;
        self.pending = false;
        self.payload.clear();
        self.header_pos = 0;
        self.payload_pos = 0;
        Ok(())
    }
}

struct Capped<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl io::Write for Capped<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("frame limit exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "bounded_tests.rs"]
mod tests;
