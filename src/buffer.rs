//! Reusable byte buffering and storage management.

// Examples retain the intended public import path. While this module is private,
// their code is checked by the example_* unit tests instead of external doctests.

#[cfg(feature = "nightly")]
use std::io::BorrowedBuf;
use std::io::{self, Read};
use std::ops::{Bound, Index, RangeBounds};
use std::{ptr, slice};

use bytes::{Buf, Bytes, BytesMut};

/// A growable byte buffer with space for incoming data.
///
/// Add data with [`extend_from_slice`](Self::extend_from_slice), or read it
/// from a source with [`read_from`](Self::read_from). Once you have processed
/// some data, consume it so the space can be reused.
///
/// Use [`take_view`](Self::take_view) to borrow a slice, or
/// [`take_bytes`](Self::take_bytes) to keep an owned `BytesMut`. Both let you
/// choose how much input to consume. To discard data without returning it,
/// use [`consume`](Self::consume).
///
/// Adding data can allocate or copy existing bytes to make room. The initial
/// capacity is not a limit on how much data the buffer can hold.
///
/// # Examples
///
/// ```ignore
/// use bytesreader::BytesBuf;
///
/// let mut buffer = BytesBuf::with_capacity(8);
/// buffer.extend_from_slice(b"abcdef");
///
/// let view = buffer.take_view(..4, None);
/// assert_eq!(view, b"abcd");
/// assert_eq!(buffer.buffer(), b"ef");
///
/// buffer.extend_from_slice(b"ghij");
/// assert_eq!(buffer.buffer(), b"efghij");
/// assert_eq!(buffer.capacity(), 8);
/// ```
//
// The current BytesMut view is divided into four regions:
//
// +----------+-----------+-----------+----------------+
// | consumed | remaining | spare_len | spare_capacity |
// +----------+-----------+-----------+----------------+
//            | buffer()  |
// |       filled()       |
//                        |          spare()           |
// |             buf.len()            |
// |                  buf.capacity()                   |
//
// consumed counts bytes already consumed; remaining counts the bytes returned
// by buffer(). spare_len is initialized space after those bytes, and
// spare_capacity is the remaining uninitialized capacity. The last two
// regions together form spare().
//
// BytesMut owns the accounting for storage outside this view. Even after a
// reallocation it can retain a prefix offset, so capacity() need not describe
// the whole allocation.
//
// Between operations, consumed + remaining <= buf.len() <= buf.capacity().
// buf.len() includes the initialized portion of spare space. Raw appends
// temporarily lower it to borrow capacity as MaybeUninit<u8>, then restore it
// once all bytes up to the new length are initialized.
// read_from tracks initialized space separately from committed input. The
// nightly path lends spare capacity through BorrowedBuf. Errors and panics
// never append input or leave uninitialized bytes included in buf.len().
//
// Split results own disjoint views that may outlive this buffer. They can clear
// and uninitialize their storage. Reclaiming it must not expose those bytes as
// remaining data.
#[derive(Debug)]
pub struct BytesBuf {
    // Holds consumed and remaining bytes, plus initialized spare space.
    buf: BytesMut,
    consumed: usize,
    remaining: usize,
    // Refill size retained across splitting; updated when storage is acquired
    // or grows.
    buffer_size: usize,
}

impl Default for BytesBuf {
    fn default() -> Self {
        Self::new()
    }
}

// Retain the complete API for a possible public export. BytesReader currently
// uses only part of it; the remaining operations are exercised by unit tests.
#[cfg_attr(not(test), allow(dead_code))]
impl BytesBuf {
    /// Creates an empty buffer without allocating.
    #[inline]
    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    /// Creates an empty buffer with room for at least `capacity` bytes.
    ///
    /// A capacity of zero leaves allocation until space is needed.
    ///
    /// # Panics
    ///
    /// Panics if the requested capacity exceeds `isize::MAX` bytes.
    #[inline]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BytesBuf"))]
    pub fn with_capacity(capacity: usize) -> Self {
        let buf = BytesMut::with_capacity(capacity);
        Self {
            buffer_size: buf.capacity(),
            buf,
            consumed: 0,
            remaining: 0,
        }
    }

    /// Tries to create an empty buffer with room for at least `capacity` bytes.
    ///
    /// A capacity of zero does not allocate.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::OutOfMemory`] if `capacity` is too large or
    /// allocation fails.
    pub fn try_with_capacity(capacity: usize) -> io::Result<Self> {
        let mut storage = Vec::<u8>::new();
        storage
            .try_reserve_exact(capacity)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        // bytes 1.12 implements this through Vec::from_iter followed by its
        // internal from_vec. Vec's unadvanced IntoIter reuses the allocation,
        // including for an empty Vec, so no initialization or second allocation
        // is needed. The constructor tests check capacity and allocation count
        // to catch changes to that behavior in bytes or the standard library.
        let buf = BytesMut::from_iter(storage);
        Ok(Self {
            buffer_size: buf.capacity(),
            buf,
            consumed: 0,
            remaining: 0,
        })
    }

    /// Returns the buffer's capacity in bytes, including consumed space.
    ///
    /// Use [`spare`](Self::spare) for the space currently available to append
    /// data. Splitting reduces this capacity; reclaiming space can increase it.
    /// It does not measure memory held by previously split results.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Returns `true` if no bytes remain to be read.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.remaining == 0
    }

    /// Returns the number of consumed bytes still held in the buffer.
    ///
    /// These bytes can be restored with [`unconsume`](Self::unconsume).
    /// Discarding consumed bytes reduces this count.
    #[inline]
    pub fn consumed(&self) -> usize {
        self.consumed
    }

    /// Returns the number of bytes available to read or take from the buffer.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Returns the number of data bytes in the buffer, including consumed bytes.
    ///
    /// For example, appending six bytes and consuming two leaves `filled()`
    /// at six and [`remaining`](Self::remaining) at four.
    ///
    /// Consuming data does not change this count. Discarding consumed bytes
    /// or splitting off data reduces it; appending data increases it.
    #[inline]
    pub fn filled(&self) -> usize {
        // SAFETY: both regions fit within buf.len(), so their sum cannot overflow.
        self.consumed + self.remaining
    }

    /// Returns how many more bytes can be appended without making room first.
    ///
    /// Excludes space occupied by consumed bytes. Call
    /// [`reserve`](Self::reserve) to request more.
    #[inline]
    pub fn spare(&self) -> usize {
        // SAFETY: consumed + remaining <= buf.len() <= capacity, so neither
        // subtraction can underflow.
        self.buf.capacity() - self.consumed - self.remaining
    }

    /// Removes all bytes from the buffer, keeping its capacity for reuse.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::with_capacity(32);
    /// buf.extend_from_slice(b"hello");
    /// let capacity = buf.capacity();
    /// buf.clear();
    ///
    /// assert!(buf.is_empty());
    /// assert_eq!(buf.capacity(), capacity);
    /// ```
    #[inline]
    pub fn clear(&mut self) {
        self.consumed = 0;
        self.remaining = 0;
    }

    /// Returns a slice of the remaining data.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello world");
    /// buf.consume(6);
    ///
    /// assert_eq!(buf.buffer(), b"world");
    /// ```
    #[inline]
    pub fn buffer(&self) -> &[u8] {
        // SAFETY: consumed + remaining <= buf.len() places these remaining
        // bytes within initialized buf. BytesMut supplies a non-null
        // pointer even for an empty view; u8 requires only byte alignment.
        // Borrowing self ties the result to the owner and prevents mutation.
        unsafe { slice::from_raw_parts(self.buf.as_ptr().add(self.consumed), self.remaining()) }
    }

    /// Returns `range` as an owned [`BytesMut`] and consumes a prefix of the buffer.
    ///
    /// Pass `None` to consume through the end of the range, or `Some(n)` to
    /// consume exactly `n` bytes.
    ///
    /// If any selected bytes must stay in the buffer, copies the selection
    /// into new storage. Otherwise, splits off the selection without copying
    /// its bytes. Splitting may still allocate. All indices refer to the
    /// buffer before this call.
    ///
    /// # Panics
    ///
    /// Panics if the range is invalid or you ask to consume more bytes than remain.
    /// No bytes are consumed in either case.
    #[inline(always)]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BytesBuf"))]
    pub fn take_bytes(
        &mut self,
        range: impl RangeBounds<usize>,
        consume: Option<usize>,
    ) -> BytesMut {
        match consume {
            None => self.split_bytes(range, 0),
            Some(consume) => {
                let end = match range.end_bound() {
                    Bound::Included(&end) => end.checked_add(1).expect("range end overflow"),
                    Bound::Excluded(&end) => end,
                    Bound::Unbounded => self.remaining(),
                };
                let range = (range.start_bound().cloned(), Bound::Excluded(end));
                match consume.checked_sub(end) {
                    Some(addition) => self.split_bytes(range, addition),
                    None => {
                        let view = self.take_view_with_consume(range, consume);
                        let mut bytes = BytesMut::with_capacity(view.len());
                        bytes.extend_from_slice(view);
                        bytes
                    }
                }
            }
        }
    }

    /// Returns the bytes in `range` as a [`BytesMut`], consuming everything
    /// through the end of that range and another `addition` bytes after it.
    ///
    /// For example, `split_bytes(1..4, 1)` returns `abc` from `<abc>tail`
    /// and leaves `tail`. All indices refer to [`buffer`](Self::buffer)
    /// before the call.
    ///
    /// May allocate, but does not copy the bytes. The returned bytes can be
    /// modified independently and remain valid after the buffer is dropped.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"<hello>tail");
    /// let bytes = buf.take_bytes(1..6, Some(7));
    ///
    /// assert_eq!(&bytes[..], b"hello");
    /// assert_eq!(buf.buffer(), b"tail");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `range` is invalid or its end plus `addition` exceeds
    /// `self.remaining()`. The buffer is unchanged in either case.
    // Inline so constant frame bounds can eliminate unused range-handling
    // branches.
    #[inline(always)]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BytesBuf"))]
    fn split_bytes(&mut self, range: impl RangeBounds<usize>, addition: usize) -> BytesMut {
        let len = self.remaining();
        let end = match range.end_bound() {
            Bound::Included(&end) => end.checked_add(1).expect("range end overflow"),
            Bound::Excluded(&end) => end,
            Bound::Unbounded => len,
        };
        let start = match range.start_bound() {
            Bound::Included(&start) => start,
            Bound::Excluded(&start) => start.checked_add(1).expect("range start overflow"),
            Bound::Unbounded => 0,
        };
        assert!(start <= end && end <= len, "bytes range out of bounds");
        // SAFETY: end <= len makes len - end valid. Checking addition against
        // that remainder bounds end + addition by remaining without overflow.
        assert!(
            addition <= len - end,
            "cannot consume more bytes than remain"
        );
        // Split before discarding prefixes: promoting BytesMut to shared
        // storage can allocate. An allocation panic must leave these counts
        // consistent.
        // SAFETY: start <= end <= remaining and consumed + remaining <=
        // buf.len() bound both offsets by the initialized length.
        let skip = self.consumed + start;
        let mut bytes = self.buf.split_to(self.consumed + end);
        // SAFETY: end + addition <= remaining prevents subtraction underflow.
        // split_to removes old consumed + end bytes; the new counts sum to
        // old remaining - end, within the remaining initialized length.
        self.remaining -= end + addition;
        self.consumed = addition;
        if skip != 0 {
            // The checked range puts skip within bytes. split_to has already
            // promoted both halves to shared storage, so advance cannot
            // allocate.
            bytes.advance(skip);
        }
        bytes
    }

    /// Returns the bytes in `range` as a slice and consumes a prefix of the buffer.
    ///
    /// Pass `None` to consume through the end of the range, or `Some(n)` to
    /// consume exactly `n` bytes. `Some(0)` keeps all input in the buffer.
    ///
    /// Both arguments refer to [`buffer`](Self::buffer) before the call.
    /// The slice can include bytes that remain in the buffer.
    ///
    /// No bytes are copied. Finish using the slice before modifying the buffer.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello world");
    /// let view = buf.take_view(6..11, Some(6));
    ///
    /// assert_eq!(view, b"world");
    /// assert_eq!(buf.buffer(), b"world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if the range is invalid or you ask to consume more bytes than remain.
    /// No bytes are consumed in either case.
    #[inline(always)]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BytesBuf"))]
    pub fn take_view(&mut self, range: impl RangeBounds<usize>, consume: Option<usize>) -> &[u8] {
        // Dispatch before range handling. Combining the two paths regressed some
        // small-record file benchmarks with explicit consumption. Keep the private
        // extraction paths separate so each can optimize with its caller.
        match consume {
            Some(consume) => self.take_view_with_consume(range, consume),
            None => self.take_view_with_none(range),
        }
    }

    #[inline]
    fn take_view_with_consume(&mut self, range: impl RangeBounds<usize>, consume: usize) -> &[u8] {
        let len = self.remaining();
        let end = match range.end_bound() {
            Bound::Included(&end) => end.checked_add(1).expect("range end overflow"),
            Bound::Excluded(&end) => end,
            Bound::Unbounded => len,
        };
        let start = match range.start_bound() {
            Bound::Included(&start) => start,
            Bound::Excluded(&start) => start.checked_add(1).expect("range start overflow"),
            Bound::Unbounded => 0,
        };
        assert!(start <= end && end <= len, "view range out of bounds");
        assert!(consume <= len, "cannot consume more bytes than remain");
        // SAFETY: start and consume are at most remaining. Adding either to
        // consumed is bounded by buf.len(); subtracting consume cannot
        // underflow. The updates preserve consumed + remaining.
        let offset = self.consumed + start;
        self.consumed += consume;
        self.remaining -= consume;
        // SAFETY: the checked range lies within the previously remaining data.
        // start <= end makes end - start valid, and offset + (end - start)
        // is at most buf.len(). Consuming changes only the counts, so those
        // initialized bytes remain in place. BytesMut provides a non-null,
        // byte-aligned pointer, including for an empty slice. The returned
        // borrow prevents further mutation.
        unsafe { slice::from_raw_parts(self.buf.as_ptr().add(offset), end - start) }
    }

    #[inline]
    fn take_view_with_none(&mut self, range: impl RangeBounds<usize>) -> &[u8] {
        let len = self.remaining();
        let end = match range.end_bound() {
            Bound::Included(&end) => end.checked_add(1).expect("range end overflow"),
            Bound::Excluded(&end) => end,
            Bound::Unbounded => len,
        };
        let start = match range.start_bound() {
            Bound::Included(&start) => start,
            Bound::Excluded(&start) => start.checked_add(1).expect("range start overflow"),
            Bound::Unbounded => 0,
        };
        assert!(start <= end && end <= len, "view range out of bounds");
        // SAFETY: start <= end <= remaining bounds consumed + start and
        // consumed + end by buf.len(), so neither addition can overflow.
        // Subtracting end cannot underflow; the sum of the counts is unchanged.
        let offset = self.consumed + start;
        self.consumed += end;
        self.remaining -= end;
        // SAFETY: the checked range lies within the previously remaining data.
        // start <= end makes end - start valid, and offset + (end - start)
        // is at most buf.len(). Consuming changes only the counts, so those
        // initialized bytes remain in place. BytesMut provides a non-null,
        // byte-aligned pointer, including for an empty slice. The returned
        // borrow prevents further mutation.
        unsafe { slice::from_raw_parts(self.buf.as_ptr().add(offset), end - start) }
    }

    /// Consumes the first `amt` bytes from the buffer.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello world");
    /// buf.consume(6);
    /// assert_eq!(buf.buffer(), b"world");
    ///
    /// buf.consume(5);
    /// assert!(buf.is_empty());
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if fewer than `amt` bytes remain.
    #[inline]
    pub fn consume(&mut self, amt: usize) {
        if amt > 0 {
            assert!(
                amt <= self.remaining,
                "cannot consume more bytes than remain"
            );
            // SAFETY: amt <= remaining bounds consumed + amt by buf.len() and
            // prevents subtraction underflow. The sum of the counts is unchanged.
            self.consumed += amt;
            self.remaining -= amt;
        }
    }

    /// Calls `visitor` with the first `amt` bytes, then consumes them and
    /// returns `true`.
    ///
    /// If fewer than `amt` bytes remain, returns `false` without calling
    /// `visitor` or consuming data. If `amt` is zero, calls `visitor` with an
    /// empty slice.
    /// The slice is borrowed without allocating or copying data.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"abc");
    /// let mut prefix = [0; 2];
    /// assert!(buf.consume_with(2, |bytes| prefix.copy_from_slice(bytes)));
    /// assert_eq!(&prefix, b"ab");
    /// assert_eq!(buf.buffer(), b"c");
    /// assert!(!buf.consume_with(2, |_| unreachable!()));
    /// ```
    ///
    /// # Panics
    ///
    /// If `visitor` panics, no bytes are consumed.
    #[inline]
    pub fn consume_with(&mut self, amt: usize, visitor: impl FnOnce(&[u8])) -> bool {
        if let Some(claimed) = self.buffer().get(..amt) {
            visitor(claimed);
            // SAFETY: get succeeded, so amt <= remaining. Adding amt to consumed
            // and subtracting it from remaining preserves their sum <= buf.len().
            self.consumed += amt;
            self.remaining -= amt;
            true
        } else {
            false
        }
    }

    /// Makes the last `amt` consumed bytes available for reading again.
    ///
    /// Only bytes counted by [`consumed`](Self::consumed) can be restored.
    /// Operations such as [`compact`](Self::compact) can discard those bytes.
    /// Does not allocate or copy data.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"abc");
    /// buf.consume(2);
    /// buf.unconsume(1);
    /// assert_eq!(buf.buffer(), b"bc");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `amt` exceeds [`consumed`](Self::consumed), without changing
    /// the buffer.
    #[inline]
    pub fn unconsume(&mut self, amt: usize) {
        assert!(amt <= self.consumed, "cannot restore discarded input");
        // SAFETY: amt <= consumed prevents subtraction underflow. Adding amt
        // to remaining keeps consumed + remaining unchanged and <= buf.len(),
        // so only initialized bytes already owned by this view are restored.
        self.consumed -= amt;
        self.remaining += amt;
    }

    /// Reclaims the space occupied by consumed bytes.
    ///
    /// May copy remaining bytes to make that space available for appending.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::with_capacity(16);
    /// buf.extend_from_slice(b"hello world");
    /// buf.consume(6);
    /// assert_eq!(buf.spare(), 5);
    ///
    /// buf.compact();
    ///
    /// assert_eq!(buf.buffer(), b"world");
    /// assert_eq!(buf.spare(), 11);
    /// ```
    #[inline]
    pub fn compact(&mut self) {
        if self.is_empty() {
            self.clear();
        } else if self.consumed != 0 {
            // SAFETY: consumed + remaining <= buf.len() bounds the source end
            // without overflow; the destination ends at remaining <= buf.len().
            // Source and destination overlap when less than half the data
            // has been consumed. copy_within supports that overlap.
            self.buf
                .copy_within(self.consumed..(self.consumed + self.remaining), 0);
            self.consumed = 0;
        }
    }

    /// Reserves space to append at least `additional` more bytes.
    ///
    /// May reserve more space than requested and discard consumed bytes
    /// when needed.
    ///
    /// If enough space is already available, this does not allocate or copy.
    /// Otherwise, it may allocate and copy existing bytes.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"old:hello");
    /// buf.consume(4);
    /// buf.reserve(64);
    ///
    /// assert_eq!(buf.buffer(), b"hello");
    /// assert!(buf.spare() >= 64);
    /// buf.extend_from_slice(b" world");
    /// assert_eq!(buf.buffer(), b"hello world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if the required capacity exceeds `isize::MAX` bytes. Consumed
    /// bytes may have been discarded before the panic.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.reuse_storage(additional, true);
    }

    /// Tries to make room for at least `additional` more bytes using existing
    /// storage.
    ///
    /// Returns whether enough space is available after the attempt. Use
    /// [`reserve`](Self::reserve) to allow allocation when more storage is needed.
    ///
    /// May discard consumed bytes even when it returns `false`.
    ///
    /// May copy existing bytes. Does not allocate new byte storage, although
    /// discarding consumed bytes can itself allocate on large buffers.
    /// Retaining split results can prevent reclamation. A failed attempt can
    /// leave less reusable space; call [`compact`](Self::compact) first if
    /// consumed space must remain available.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::with_capacity(8);
    /// buf.extend_from_slice(b"abcdefgh");
    /// buf.consume(4);
    ///
    /// assert!(buf.try_reclaim(2));
    /// assert_eq!(buf.buffer(), b"efgh");
    /// assert_eq!(buf.capacity(), 8);
    ///
    /// buf.consume(1);
    /// assert!(!buf.try_reclaim(usize::MAX));
    /// assert_eq!(buf.buffer(), b"fgh");
    /// ```
    #[inline]
    pub fn try_reclaim(&mut self, additional: usize) -> bool {
        self.reuse_storage(additional, false)
    }

    #[inline(always)]
    fn reuse_storage(&mut self, additional: usize, allocate: bool) -> bool {
        if additional <= self.spare() {
            return true;
        }

        // Compact only if it supplies the whole request and moves no more
        // bytes than have been consumed. This prevents repeated small appends
        // from copying the same large remainder on every reservation.
        // SAFETY: spare + consumed == capacity - remaining <= capacity.
        if additional <= self.spare() + self.consumed && self.consumed >= self.remaining {
            self.compact();
            return true;
        }

        // Keep accounting valid if a subsequent reservation panics.
        // advance can allocate BytesMut's shared header when its inline offset
        // overflows (past 128 MiB - 1 on 32-bit targets). Thus even the
        // allocate=false path does not guarantee zero allocator calls.
        if self.consumed != 0 {
            self.buf.advance(self.consumed);
            self.consumed = 0;
        }

        // BytesMut uses its length to calculate the required capacity and the
        // cost of copying data back into released space. Exclude the spare tail
        // so it does not inflate either: reserve could otherwise allocate more
        // memory, or try_reclaim could fail despite room for the data and the
        // requested append space.
        // This also discards initialization tracking for the tail.
        //
        // SAFETY: advancing past consumed bytes leaves the initialized remaining
        // bytes at the start of buf. remaining <= buf.len() <= buf.capacity(),
        // so this only shortens the length and exposes no new bytes.
        unsafe { self.buf.set_len(self.remaining) };
        if allocate {
            self.buf.reserve(additional);
            self.buffer_size = self.buffer_size.max(self.capacity());
            true
        } else {
            let reclaimed = self.buf.try_reclaim(additional);
            if reclaimed {
                // Reclaiming can restore capacity outside the current view;
                // keep the recorded refill size at least as large as that view.
                self.buffer_size = self.buffer_size.max(self.capacity());
            }
            reclaimed
        }
    }

    /// Ensures at least `len` initialized bytes of append space.
    ///
    /// Fills newly initialized bytes with `val`, leaving already initialized
    /// bytes unchanged. Does not allocate or append data.
    ///
    /// The caller must ensure `len <= self.spare()`.
    #[cfg(any(test, not(feature = "nightly")))]
    #[inline]
    fn try_init(&mut self, val: u8, len: usize) {
        debug_assert!(len <= self.spare(), "insufficient append space");
        // SAFETY: consumed + remaining <= buf.len(), and the caller's bound on
        // len keeps the final sum within capacity. Neither addition can overflow.
        let end = self.filled() + len;
        if end > self.buf.len() {
            // SAFETY: this branch establishes end > buf.len().
            let additional = end - self.buf.len();
            let spare = self.buf.spare_capacity_mut();

            // SAFETY: the caller's bound on len keeps end within capacity.
            // Filling exactly additional bytes extends the initialized prefix
            // through end without holes or overwriting initialized bytes.
            unsafe {
                ptr::write_bytes(spare.as_mut_ptr(), val, additional);
                self.buf.set_len(end);
            }
        }
    }

    /// Reads from the source once, appends the data, and returns the number
    /// of bytes added.
    ///
    /// Makes room as needed before reading. The reader always receives a
    /// nonempty destination.
    ///
    /// # Errors
    ///
    /// Returns errors from the reader, including [`io::ErrorKind::Interrupted`],
    /// without retrying or adding data from that call. Making room can still
    /// discard previously consumed bytes.
    ///
    /// # Panics
    ///
    /// Panics if the required capacity exceeds `isize::MAX` bytes, the reader
    /// panics, or `read` reports more bytes than the destination can hold.
    // Inline to optimize buffer access with the concrete Read implementation.
    #[inline(always)]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BytesBuf"))]
    pub fn read_from<R: ?Sized + Read>(&mut self, reader: &mut R) -> io::Result<usize> {
        // Always supply space: an empty destination could return zero without
        // reaching EOF. Reclamation or growth may change all the bounds below.
        self.make_room();
        #[cfg(feature = "nightly")]
        {
            self.write_uninit_buf(reader)
        }
        #[cfg(not(feature = "nightly"))]
        {
            self.write_init_buf(reader)
        }
    }

    // The caller prepares append space with make_room. Initialize only the
    // missing tail before lending it to Read::read; preserve prepared bytes
    // for subsequent reads, including after an error or panic.
    #[cfg(not(feature = "nightly"))]
    #[inline(always)]
    fn write_init_buf<R: ?Sized + Read>(&mut self, reader: &mut R) -> io::Result<usize> {
        self.try_init(0, self.spare());
        // SAFETY: consumed + remaining <= buf.len() bounds filled and makes
        // buf.len() - filled nonnegative.
        let filled = self.filled();
        let available = self.buf.len() - filled;
        // SAFETY: consumed + remaining <= buf.len() by the buffer invariant.
        // try_init initialized the entire append space, so filled..buf.len()
        // is a valid initialized slice, exclusively borrowed through &mut self.
        let dst = unsafe { self.buf.get_unchecked_mut(filled..) };
        let nread = reader.read(dst)?;

        // Read is a safe trait: reject an invalid count before it can expose
        // bytes outside the destination or overflow the remaining count. Panic
        // on this contract violation, matching the standard read_buf fallback.
        assert!(
            nread <= available,
            "Read returned {nread} bytes for a buffer of {available} bytes"
        );
        // SAFETY: nread <= buf.len() - (consumed + remaining), so the updated
        // count cannot overflow and consumed + remaining remains <= buf.len().
        self.remaining += nread;
        Ok(nread)
    }

    #[cfg(feature = "nightly")]
    #[inline(always)]
    fn write_uninit_buf<R: ?Sized + Read>(&mut self, reader: &mut R) -> io::Result<usize> {
        let capacity = self.buf.capacity();
        // SAFETY: consumed + remaining <= buf.len() <= capacity.
        let filled = self.filled();
        // buf.len() includes initialized spare bytes; filled ends the input.
        // Neither boundary implies that those bytes contain zeros.
        let mut dst = if self.buf.len() == capacity {
            // From<&mut [u8]> marks the destination as initialized without
            // writing to it. The default read_buf can then call read() without
            // clearing space that was initialized by an earlier operation.
            // SAFETY: consumed + remaining <= buf.len() by the buffer invariant.
            // The tail is initialized and exclusively borrowed through self.
            BorrowedBuf::from(unsafe { self.buf.get_unchecked_mut(filled..) })
        } else {
            // This nightly's BorrowedBuf records initialization with a bool,
            // so it cannot describe an initialized prefix within the tail.
            // Treat the whole tail as potentially uninitialized to keep the
            // full read size. The read() fallback may clear that prefix again;
            // a native read_buf implementation can fill the tail directly.
            //
            // SAFETY: filled <= buf.len(); shortening leaves only initialized
            // input exposed if the reader panics while filling spare capacity.
            unsafe { self.buf.set_len(filled) };
            BorrowedBuf::from(self.buf.spare_capacity_mut())
        };

        // read_buf may advance its cursor and then return an error. Keep the
        // result until initialization has been recorded, but do not change
        // remaining yet: an error or panic must not append that partial input.
        let result = reader.read_buf(dst.unfilled());
        let nread = dst.len();
        // Remember a fully initialized tail even after a short read or error,
        // so a later read() fallback need not initialize it again. Otherwise,
        // only the cursor's filled prefix is known to be initialized; do not
        // restore the partially initialized tail discarded before the call.
        let len = if dst.is_init() {
            capacity
        } else {
            // SAFETY: dst covers capacity - filled bytes, and BorrowedBuf
            // bounds nread by that length, so this sum is at most capacity.
            filled + nread
        };
        // SAFETY: the existing input and BorrowedBuf's filled prefix form a
        // contiguous initialized range within capacity. If is_init is true,
        // the remaining tail is initialized as well.
        unsafe { self.buf.set_len(len) };
        result?;
        // Initialization alone does not make bytes input. Commit only the
        // bytes reported by a successful read, including zero at EOF.
        // SAFETY: filled + nread <= len, so remaining + nread cannot overflow
        // and the updated consumed + remaining stays within buf.len().
        self.remaining += nread;
        Ok(nread)
    }

    // Prepare append space for one read, growing for long frames or recovering
    // space for another batch. read_from exposes the resulting tail to Read.
    #[inline]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BytesBuf"))]
    fn make_room(&mut self) {
        if self.is_empty() {
            // All input was consumed; resetting the counts recovers that space
            // without copying data or changing the initialized length.
            self.clear();
        }

        // Target half the recorded size as append space. Splitting can shrink
        // the current view without lowering this target. This is a reservation
        // threshold, not a prediction of how many bytes Read will return; even
        // a small shortfall can trigger reserve. Zero-capacity buffers request
        // one byte.
        let min_spare = self.buffer_size.div_ceil(2).max(1);

        // Keep the current view and initialized tail when they supply the
        // batch.
        if min_spare <= self.spare() {
            return;
        }

        // Frame boundaries need not align with the end of the buffer. After
        // earlier frames are consumed, an incomplete frame can remain at the
        // tail. Compaction makes room to append more input while keeping that
        // frame contiguous.
        // Keep buf.len() unchanged to retain initialized spare space. Only
        // move when the consumed prefix is at least as large as the data kept
        // and reclaiming it supplies the next read batch.
        // SAFETY: spare + consumed == capacity - remaining <= capacity.
        if min_spare <= self.spare() + self.consumed && self.consumed >= self.remaining {
            // SAFETY: consumed + remaining <= buf.len() bounds the source end
            // without overflow; copy_within permits overlapping ranges.
            self.buf
                .copy_within(self.consumed..(self.consumed + self.remaining), 0);
            self.consumed = 0;
            return;
        }

        // Exclude consumed bytes before asking BytesMut to reclaim released
        // split space or allocate.
        if self.consumed != 0 {
            self.buf.advance(self.consumed);
            self.consumed = 0;
        }

        // Exclude the spare tail from BytesMut's data length before reserving.
        // Counting it as data would overstate the amount to retain and copy,
        // potentially forcing allocation when released space could be reused.
        // This also discards initialization tracking for the tail.
        //
        // SAFETY: consumed bytes have been removed, so 0..remaining contains the
        // initialized data. remaining <= buf.len() <= buf.capacity(), making
        // this a length reduction that exposes no new bytes.
        debug_assert_eq!(self.consumed, 0);
        unsafe { self.buf.set_len(self.remaining) };

        // Double the recorded capacity for a long frame. Otherwise, ask only
        // for the normal batch so BytesMut can reclaim released split space
        // without growing the allocation.
        let additional = if self.remaining > min_spare {
            let cap = self.buffer_size.saturating_mul(2).min(isize::MAX as usize);
            // SAFETY: buffer_size tracks at least the current capacity, and
            // BytesMut's length is at most isize::MAX. Both bounds used to
            // form cap are therefore >= buf.len(), preventing underflow.
            // A full maximum-sized buffer must fail reservation instead of
            // supplying an empty destination that could be mistaken for EOF.
            (cap - self.buf.len()).max(1)
        } else {
            min_spare
        };
        self.buf.reserve(additional);
        // Record reservation results without lowering the size after a split.
        // A larger returned capacity also raises future half-size batch
        // requests.
        self.buffer_size = self.buffer_size.max(self.buf.capacity());
    }

    /// Splits the bytes at `at`, returning the first part.
    ///
    /// Returns the first `at` bytes as a [`BytesMut`], leaving the rest in
    /// the buffer.
    ///
    /// May allocate, but does not copy the bytes. Both parts can be modified
    /// independently. The returned bytes remain valid after the buffer is
    /// dropped.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello world");
    /// let first = buf.split_to(5);
    ///
    /// assert_eq!(&first[..], b"hello");
    /// assert_eq!(buf.buffer(), b" world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if fewer than `at` bytes remain.
    #[inline]
    pub fn split_to(&mut self, at: usize) -> BytesMut {
        assert!(
            at <= self.remaining(),
            "split_to out of bounds: {:?} <= {:?}",
            at,
            self.remaining(),
        );
        let offset = self.consumed;
        // SAFETY: at <= remaining and consumed + remaining <= buf.len() bound
        // offset + at by the initialized length without overflow.
        let end = offset + at;

        let mut other = self.buf.split_to(end);

        // Exclude the consumed prefix from the returned bytes.
        if offset != 0 {
            other.advance(offset);
        }

        // SAFETY: at <= remaining prevents underflow. After splitting at end,
        // remaining - at is within the remaining initialized length.
        self.remaining -= at;
        self.consumed = 0;

        other
    }

    /// Splits the bytes at `at`, returning the second part.
    ///
    /// Keeps the first `at` bytes in the buffer and returns the rest as a
    /// [`BytesMut`].
    ///
    /// May allocate, but does not copy the bytes. Both parts can be modified
    /// independently. The returned bytes remain valid after the buffer is
    /// dropped.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello world");
    /// let second = buf.split_off(5);
    ///
    /// assert_eq!(buf.buffer(), b"hello");
    /// assert_eq!(&second[..], b" world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if fewer than `at` bytes remain.
    #[inline]
    pub fn split_off(&mut self, at: usize) -> BytesMut {
        assert!(
            at <= self.remaining(),
            "split_off out of bounds: {:?} <= {:?}",
            at,
            self.remaining(),
        );

        // SAFETY: at <= remaining bounds consumed + at by buf.len() and makes
        // remaining - at nonnegative. The returned view contains that many
        // initialized bytes after split.
        let split = self.consumed + at;
        let mut other = self.buf.split_off(split);
        other.truncate(self.remaining - at);
        self.remaining = at;
        other
    }

    /// Copies the bytes in `extend` to the end of the buffer.
    ///
    /// Reserves additional space if needed.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello");
    /// buf.extend_from_slice(b" world");
    ///
    /// assert_eq!(buf.buffer(), b"hello world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if the required capacity exceeds `isize::MAX` bytes.
    #[inline]
    pub fn extend_from_slice(&mut self, extend: &[u8]) {
        let cnt = extend.len();
        self.reserve(cnt);
        let len = self.buf.len();
        // SAFETY: consumed + remaining <= buf.len(). reserve guarantees cnt
        // bytes after filled, so filled + cnt and remaining + cnt cannot
        // overflow and the updated counts fit the initialized length below.
        let filled = self.filled();

        // SAFETY: reserve guarantees filled + cnt <= capacity. extend is a
        // valid &[u8] containing cnt readable bytes. It cannot borrow this
        // view while this method holds &mut self. If it comes from a previously
        // split BytesMut sharing the allocation, that region is excluded
        // from this view's capacity. In both cases it is disjoint from the
        // destination filled..filled+cnt.
        // set_len(0) changes only metadata; it does not erase the old bytes.
        // The spare slice then covers the full capacity as MaybeUninit<u8>,
        // giving the destination pointer access to the entire reserved range.
        // No allocation or user code runs between taking the pointer and
        // copying.
        // Old bytes 0..len remain initialized, and the copy initializes
        // filled..filled+cnt. Since filled <= len, their union has no gap,
        // so restoring max(len, filled+cnt) exposes only initialized bytes.
        unsafe {
            self.buf.set_len(0);
            let dst = self.buf.spare_capacity_mut().as_mut_ptr().cast::<u8>();
            ptr::copy_nonoverlapping(extend.as_ptr(), dst.add(filled), cnt);
            self.buf.set_len(len.max(filled + cnt));
        }
        self.remaining += cnt;
    }

    /// Copies the bytes in `range` and appends them to the end of the buffer.
    ///
    /// The range is relative to [`buffer`](Self::buffer), so index zero is its
    /// first byte. Reserves additional space if needed.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"old:abc");
    /// buf.consume(4);
    /// buf.extend_from_within(1..3);
    ///
    /// assert_eq!(buf.buffer(), b"abcbc");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `range` is invalid or the required capacity exceeds
    /// `isize::MAX` bytes.
    #[inline]
    pub fn extend_from_within(&mut self, range: impl RangeBounds<usize>) {
        let start = match range.start_bound() {
            Bound::Included(&start) => start,
            Bound::Excluded(&start) => start.checked_add(1).expect("range start overflow"),
            Bound::Unbounded => 0,
        };
        let extend = self
            .buffer()
            .index((Bound::Included(start), range.end_bound().cloned()));
        // Keep offsets, not pointers, across reserve: it can move
        // the remaining input or replace the allocation.
        let cnt = extend.len();
        self.reserve(cnt);
        let len = self.buf.len();
        // SAFETY: the checked range gives start + cnt <= remaining. reserve
        // preserves remaining and provides cnt spare bytes, bounding all source
        // and destination sums below by the current capacity.
        let src_start = self.consumed + start;
        let dst_start = self.filled();

        // SAFETY: indexing input with the bounds tuple checks the range and
        // returns a subslice, so start + cnt <= remaining.
        // reserve preserves remaining data and its length, although it may move
        // the data, so offsets are computed using the updated consumed value.
        // Source:      consumed+start .. consumed+start+cnt
        // Destination: dst_start .. dst_start+cnt
        // src_start + cnt <= dst_start, so these ranges cannot overlap.
        // The source is initialized; reserve provides enough destination space.
        // set_len(0) lets both pointers derive from the same full-capacity
        // borrow; no operation in between can move the allocation. Old bytes
        // 0..len stay initialized. Since dst_start <= len, the copy extends
        // initialization without a gap before restoring the larger length.
        unsafe {
            self.buf.set_len(0);
            let ptr = self.buf.spare_capacity_mut().as_mut_ptr().cast::<u8>();
            ptr::copy_nonoverlapping(ptr.add(src_start), ptr.add(dst_start), cnt);
            self.buf.set_len(len.max(dst_start + cnt));
        }
        self.remaining += cnt;
    }
}

impl Buf for BytesBuf {
    #[inline]
    fn advance(&mut self, cnt: usize) {
        assert!(
            cnt <= self.remaining(),
            "cannot advance more bytes than remain"
        );
        // SAFETY: cnt <= remaining bounds consumed + cnt by buf.len() and
        // prevents subtraction underflow. The sum of the counts is unchanged.
        self.consumed += cnt;
        self.remaining -= cnt;
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.remaining
    }

    #[inline]
    fn chunk(&self) -> &[u8] {
        self.buffer()
    }

    /// Returns the first `len` bytes as [`Bytes`] and removes them from the buffer.
    ///
    /// The buffer keeps the bytes from `len` onwards. May allocate, but does
    /// not copy the bytes. The result remains valid after the buffer is
    /// dropped. Passing zero returns an empty result and leaves the buffer
    /// unchanged.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use bytes::Buf;
    /// use bytesreader::BytesBuf;
    ///
    /// let mut buf = BytesBuf::new();
    /// buf.extend_from_slice(b"hello world");
    /// let bytes = buf.copy_to_bytes(5);
    ///
    /// assert_eq!(&bytes[..], b"hello");
    /// assert_eq!(buf.buffer(), b" world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if fewer than `len` bytes remain.
    #[inline]
    fn copy_to_bytes(&mut self, len: usize) -> Bytes {
        if len == 0 {
            return Bytes::new();
        }
        self.split_to(len).freeze()
    }
}

#[cfg(test)]
mod test {
    use std::io::{self, Read};
    use std::mem::{self, MaybeUninit};
    use std::ops::Bound::{Excluded, Included, Unbounded};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr;

    use bytes::{Buf, BytesMut};

    use super::BytesBuf;
    use crate::test::allocations;

    impl BytesBuf {
        // Initialized bytes after the remaining data, available for the next read.
        #[inline]
        fn spare_len(&self) -> usize {
            // SAFETY: consumed + remaining <= buf.len(), so both subtractions
            // stay within the initialized length.
            self.buf.len() - self.consumed - self.remaining
        }

        /// Copies remaining bytes into new storage with room for `additional` more
        /// bytes and returns the previous storage.
        ///
        /// The returned bytes include consumed bytes and initialized spare space.
        /// Consumed bytes are discarded from the buffer.
        ///
        /// # Panics
        ///
        /// Panics if the required capacity exceeds `isize::MAX` bytes.
        fn allocate(&mut self, additional: usize) -> BytesMut {
            let len = self.remaining();
            let capacity = len
                .checked_add(additional)
                .expect("buffer capacity overflow");
            let mut allocated = BytesMut::with_capacity(capacity);
            // SAFETY: capacity is at least len, and buffer() contains len
            // initialized bytes. For nonzero len, the new allocation is disjoint
            // from the still live source. The copy initializes the new length.
            unsafe {
                ptr::copy_nonoverlapping(
                    self.buffer().as_ptr(),
                    allocated.spare_capacity_mut().as_mut_ptr().cast::<u8>(),
                    len,
                );
                allocated.set_len(len);
            }
            self.consumed = 0;
            self.remaining = len;
            self.buffer_size = self.buffer_size.max(allocated.capacity());
            mem::replace(&mut self.buf, allocated)
        }
    }

    fn segments(buffer: &BytesBuf) -> [usize; 3] {
        let parts = [buffer.consumed(), buffer.remaining(), buffer.spare()];
        assert_eq!(parts.iter().sum::<usize>(), buffer.capacity());
        parts
    }

    #[test]
    fn try_with_capacity_supports_empty_storage_and_reports_oversized_requests() {
        for capacity in [0, 32] {
            let (mut buffer, count) =
                allocations(|| BytesBuf::try_with_capacity(capacity).unwrap());
            assert!(buffer.is_empty());
            assert_eq!(buffer.filled(), 0);
            assert!(buffer.capacity() >= capacity);
            assert_eq!(count, usize::from(capacity != 0));
            buffer.extend_from_slice(b"hello");
            assert_eq!(buffer.buffer(), b"hello");
        }
        assert_eq!(
            BytesBuf::try_with_capacity(usize::MAX).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory,
        );
    }

    #[test]
    fn make_room_prepares_zero_capacity_and_grows_full_buffers() {
        let mut buffer = BytesBuf::new();
        buffer.make_room();
        assert!(buffer.spare() > 0);
        assert_eq!(buffer.spare_len(), 0);
        for _ in 0..3 {
            let data = vec![b'x'; buffer.capacity()];
            buffer.clear();
            buffer.extend_from_slice(&data);
            buffer.make_room();
            assert!(buffer.spare() >= data.len());
            assert_eq!(buffer.buffer(), data);
            assert_eq!(buffer.spare(), buffer.capacity() - data.len());
            assert_eq!(buffer.spare_len(), 0);
        }
    }

    #[test]
    fn make_room_reuses_consumed_space_after_splitting() {
        let mut buffer = BytesBuf::with_capacity(8);
        buffer.extend_from_slice(b"abcdefgh");
        let address = buffer.buf.as_ptr();
        buffer.consume(4);
        buffer.make_room();
        assert_eq!(buffer.buf.as_ptr(), address);
        assert_eq!(buffer.buffer(), b"efgh");
        assert_eq!(buffer.spare(), 4);

        let retained = buffer.split_to(4);
        buffer.make_room();
        assert_eq!(buffer.capacity(), 4);
        buffer.extend_from_slice(b"ijkl");
        buffer.consume(4);
        buffer.make_room();
        assert_eq!(buffer.capacity(), 4);
        assert_eq!(buffer.spare(), 4);
        assert_eq!(&retained[..], b"efgh");
    }

    #[test]
    fn make_room_recovers_released_split_space() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let address = buffer.buf.as_ptr();
        drop(buffer.split_off(8));
        assert_eq!(buffer.capacity(), 8);
        buffer.make_room();
        assert_eq!(buffer.buf.as_ptr(), address);
        assert_eq!(buffer.buffer(), &[b'x'; 8]);
        assert!(buffer.spare() >= 8);
    }

    #[test]
    fn read_from_refills_shared_views_with_short_or_exhausted_tails() {
        for (filled, split) in [(64, 32), (63, 32), (64, 56)] {
            let mut buffer = BytesBuf::with_capacity(64);
            buffer.extend_from_slice(&vec![b'x'; filled]);
            let retained = buffer.split_to(split);
            let mut source = &[b'y'; 32][..];
            assert_eq!(buffer.read_from(&mut source).unwrap(), 32);
            assert!(source.is_empty());
            assert_eq!(
                &buffer.buffer()[..filled - split],
                vec![b'x'; filled - split]
            );
            assert_eq!(&buffer.buffer()[filled - split..], &[b'y'; 32]);
            assert_eq!(&retained[..], vec![b'x'; split]);
        }
    }

    #[test]
    fn make_room_doubles_the_remaining_shared_view() {
        let data: Vec<_> = (0..64).collect();
        for filled in [63, 64] {
            for (split, consumed) in [(24, 24), (32, 16), (32, 24), (40, 16)] {
                let mut buffer = BytesBuf::with_capacity(64);
                buffer.extend_from_slice(&data[..filled]);
                let retained = buffer.split_to(split);
                buffer.consume(consumed);
                let capacity = buffer.capacity() - consumed;

                let (_, count) = allocations(|| {
                    buffer.make_room();
                    buffer.make_room();
                });
                assert_eq!(count, 1);
                assert!(buffer.capacity() >= capacity * 2);
                assert_eq!(buffer.buffer_size, 64);
                assert!(buffer.spare() >= capacity);
                assert_eq!(buffer.buffer(), &data[split + consumed..filled]);
                assert_eq!(&retained[..], &data[..split]);
            }
        }
    }

    #[test]
    fn make_room_grows_when_a_released_suffix_cannot_supply_a_read_batch() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let retained = buffer.split_to(48);
        buffer.reserve(24);
        buffer.extend_from_slice(&[b'y'; 8]);
        assert_eq!(buffer.capacity(), 40);
        assert_eq!(buffer.buffer_size, 64);

        let mut suffix = buffer.split_off(24);
        suffix.spare_capacity_mut().fill(MaybeUninit::uninit());
        drop(suffix);
        let (_, count) = allocations(|| {
            buffer.make_room();
            buffer.make_room();
        });
        assert_eq!(count, 1);
        assert!(buffer.capacity() >= 56);
        assert_eq!(buffer.buffer_size, buffer.capacity());
        assert!(buffer.spare() >= 32);
        assert_eq!(buffer.spare_len(), 0);
        assert_eq!(&buffer.buffer()[..16], &[b'x'; 16]);
        assert_eq!(&buffer.buffer()[16..], &[b'y'; 8]);
        assert_eq!(&retained[..], &[b'x'; 48]);
    }

    #[test]
    fn acquired_storage_sets_the_refill_size_after_splitting() {
        for requested in [8, 128] {
            for allocate in [false, true] {
                let mut buffer = BytesBuf::new();
                if allocate {
                    drop(buffer.allocate(requested));
                } else {
                    buffer.reserve(requested);
                }
                let capacity = buffer.capacity();
                buffer.extend_from_slice(&vec![b'x'; capacity - 1 - buffer.remaining()]);
                let retained = buffer.split_to(buffer.remaining());
                assert_eq!(buffer.capacity(), 1);
                let batch = vec![b'y'; capacity.div_ceil(2)];
                assert_eq!(
                    buffer.read_from(&mut batch.as_slice()).unwrap(),
                    batch.len()
                );
                assert_eq!(buffer.buffer_size, capacity);
                assert_eq!(buffer.buffer(), batch);
                assert_eq!(&retained[..], vec![b'x'; capacity - 1]);
            }
        }
    }

    #[test]
    fn read_from_refills_space_released_by_a_modified_split() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let mut prefix = buffer.split_to(32);
        prefix.clear();
        // The split owner may write through spare_capacity_mut, so its former
        // bytes cannot be assumed initialized after reclamation.
        prefix.spare_capacity_mut()[..32].fill(MaybeUninit::uninit());
        drop(prefix);
        buffer.make_room();
        assert_eq!(buffer.buffer(), &[b'x'; 32]);
        assert_eq!(buffer.spare(), 32);
        assert_eq!(buffer.read_from(&mut &b"yy"[..]).unwrap(), 2);
        assert_eq!(&buffer.buffer()[..32], &[b'x'; 32]);
        assert_eq!(&buffer.buffer()[32..], b"yy");
        if cfg!(feature = "nightly") {
            assert_eq!(buffer.buf.len(), 34);
            assert_eq!(buffer.spare_len(), 0);
        } else {
            assert_eq!(buffer.buf.len(), buffer.capacity());
            assert_eq!(buffer.spare_len(), buffer.spare());
        }
    }

    #[test]
    fn segments_exclude_space_transferred_by_splitting() {
        let mut buffer = BytesBuf::with_capacity(32);
        buffer.extend_from_slice(b"abcdefghijkl");
        assert_eq!(segments(&buffer), [0, 12, 20]);
        buffer.consume(2);
        assert_eq!(segments(&buffer), [2, 10, 20]);
        let item = buffer.split_bytes(1..4, 1);
        assert_eq!(&item[..], b"def");
        assert_eq!(segments(&buffer), [1, 5, 20]);
        drop(item);
        assert_eq!(segments(&buffer), [1, 5, 20]);
        buffer.advance(2);
        assert_eq!(segments(&buffer), [3, 3, 20]);
        let suffix = buffer.split_off(1);
        assert_eq!(&suffix[..], b"kl");
        assert_eq!(segments(&buffer), [3, 1, 0]);
        buffer.reserve(0);
        assert_eq!(segments(&buffer), [3, 1, 0]);
        buffer.compact();
        assert_eq!(segments(&buffer), [0, 1, 3]);
        assert_eq!(buffer.buffer(), b"j");
        drop(buffer.allocate(8));
        assert_eq!(segments(&buffer), [0, 1, 8]);
        assert_eq!(&suffix[..], b"kl");
    }

    #[test]
    fn reserve_after_advancing_allows_later_prefix_recovery() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[0x41; 64]);
        buffer.consume(8);
        buffer.reserve(100);
        assert_eq!(buffer.consumed(), 0);
        let capacity = buffer.capacity();
        let address = buffer.buf.as_ptr();
        drop(buffer.split_to(48));
        assert!(buffer.try_reclaim(capacity - buffer.remaining()));
        assert_eq!(buffer.buf.as_ptr(), address.wrapping_sub(8));
        assert_eq!(buffer.capacity(), capacity + 8);
        assert_eq!(buffer.buffer(), &[0x41; 8]);
    }

    #[test]
    fn suffix_reclamation_increases_capacity_without_copying() {
        for reserve in [false, true] {
            let mut buffer = BytesBuf::with_capacity(100);
            buffer.extend_from_slice(&[0x41; 8]);
            let suffix = buffer.split_off(8);
            let address = buffer.buf.as_ptr();
            assert_eq!(segments(&buffer), [0, 8, 0]);
            assert!(!buffer.try_reclaim(1));
            assert_eq!(segments(&buffer), [0, 8, 0]);
            drop(suffix);
            for additional in [1, 8, 32, 92] {
                if reserve {
                    buffer.reserve(additional);
                } else {
                    assert!(buffer.try_reclaim(additional));
                }
                assert_eq!(buffer.buf.as_ptr(), address);
                assert!(buffer.capacity() >= 8 + additional);
                assert_eq!(buffer.capacity(), buffer.remaining() + buffer.spare());
                assert!(buffer.spare() >= additional);
                let parts = segments(&buffer);
                buffer.reserve(0);
                assert!(buffer.try_reclaim(0));
                assert_eq!(segments(&buffer), parts);
            }
            assert_eq!(buffer.buffer(), &[0x41; 8]);
        }
    }

    #[test]
    fn released_prefix_can_be_reclaimed_after_further_splitting() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[0x41; 64]);
        let address = buffer.buffer().as_ptr();
        drop(buffer.split_to(48));
        assert_eq!(buffer.buffer(), &[0x41; 16]);
        let item = buffer.split_to(8);
        assert!(!buffer.try_reclaim(56));
        drop(item);
        assert!(buffer.try_reclaim(56));
        assert_eq!(buffer.buf.as_ptr(), address);
        assert_eq!(segments(&buffer), [0, 8, 56]);
    }

    #[test]
    fn split_bytes_selects_without_copying_and_consumes_the_extra_prefix() {
        use std::ops::Bound::{Excluded, Included};

        for initialized in [false, true] {
            let mut buffer = BytesBuf::with_capacity(32);
            if initialized {
                let spare = buffer.spare();
                buffer.try_init(0, spare);
                buffer.read_from(&mut io::empty()).unwrap();
            }
            buffer.extend_from_slice(b"old:abcdefgh");
            buffer.consume(4);
            let address = buffer.buffer().as_ptr();
            let initialized_spare = buffer.spare_len();

            let bytes = buffer.split_bytes((Excluded(0), Included(3)), 2);
            assert_eq!(&bytes[..], b"bcd");
            assert_eq!(bytes.as_ptr(), address.wrapping_add(1));
            assert_eq!(buffer.buffer(), b"gh");
            assert_eq!(buffer.spare_len(), initialized_spare);

            buffer.clear();
            buffer.extend_from_slice(&[b'!'; 128]);
            drop(buffer);
            assert_eq!(&bytes[..], b"bcd");
        }
    }

    #[test]
    fn extraction_handles_empty_full_and_invalid_ranges() {
        use std::ops::Bound::{Excluded, Included, Unbounded};

        assert!(BytesBuf::new().split_bytes(.., 0).is_empty());
        assert!(BytesBuf::new().take_view(.., None).is_empty());
        let mut buffer = BytesBuf::new();
        buffer.extend_from_slice(b"abcdef");
        assert!(buffer.split_bytes(2..2, 1).is_empty());
        assert_eq!(buffer.buffer(), b"def");
        assert_eq!(&buffer.split_bytes(.., 0)[..], b"def");
        assert!(buffer.is_empty());

        for (range, addition, consume) in [
            ((Included(3), Excluded(2)), 0, None),
            ((Unbounded, Excluded(7)), 0, None),
            ((Excluded(usize::MAX), Unbounded), 0, None),
            ((Unbounded, Included(usize::MAX)), 0, None),
            ((Unbounded, Excluded(2)), 5, Some(7)),
            ((Unbounded, Excluded(1)), usize::MAX, Some(usize::MAX)),
            ((Unbounded, Excluded(2)), usize::MAX - 1, Some(usize::MAX)),
        ] {
            let mut buffer = BytesBuf::new();
            buffer.extend_from_slice(b"abcdef");
            let address = buffer.buffer().as_ptr();
            let state = (
                buffer.consumed,
                (buffer.consumed + buffer.remaining),
                buffer.buf.len(),
                buffer.capacity(),
            );
            for borrowed in [true, false] {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        if borrowed {
                            buffer.take_view(range, consume);
                        } else {
                            buffer.split_bytes(range, addition);
                        }
                    }))
                    .is_err()
                );
                assert_eq!(buffer.buffer(), b"abcdef");
                assert_eq!(buffer.buffer().as_ptr(), address);
                assert_eq!(
                    (
                        buffer.consumed,
                        buffer.consumed + buffer.remaining,
                        buffer.buf.len(),
                        buffer.capacity(),
                    ),
                    state,
                );
            }
        }
    }

    #[test]
    fn copy_to_bytes_shares_only_buffered_input_and_preserves_initialized_tail() {
        for initialized in [false, true] {
            for count in [1, 3, 6] {
                let mut buffer = BytesBuf::with_capacity(16);
                if initialized {
                    let spare = buffer.spare();
                    buffer.try_init(0, spare);
                    buffer.read_from(&mut io::empty()).unwrap();
                }
                buffer.extend_from_slice(b"abcdefgh");
                buffer.consume(2);
                let address = buffer.buffer().as_ptr();
                let initialized_spare = buffer.spare_len();

                let bytes = buffer.copy_to_bytes(count);
                assert_eq!(bytes.as_ptr(), address, "extraction must not copy input");
                assert_eq!(&bytes[..], &b"cdefgh"[..count]);
                assert_eq!(buffer.buffer(), &b"cdefgh"[count..]);
                assert_eq!(buffer.consumed(), 0);
                assert_eq!(buffer.spare_len(), initialized_spare);

                // A retained view must survive both reuse and growth of the
                // owner.
                buffer.extend_from_slice(b"ij");
                buffer.reserve(128);
                buffer.extend_from_slice(&[b'!'; 64]);
                drop(buffer);
                assert_eq!(&bytes[..], &b"cdefgh"[..count]);
            }
        }
    }

    #[test]
    fn copy_to_bytes_zero_and_invalid_lengths_preserve_buffer_state() {
        let mut buffer = BytesBuf::with_capacity(16);
        let spare = buffer.spare();
        buffer.try_init(0, spare);
        buffer.read_from(&mut &b"abcdefgh"[..]).unwrap();
        buffer.consume(2);
        let before = (
            buffer.buffer().as_ptr(),
            buffer.consumed,
            (buffer.consumed + buffer.remaining),
            buffer.buf.len(),
            buffer.capacity(),
        );
        assert!(buffer.copy_to_bytes(0).is_empty());
        for count in [7, usize::MAX] {
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.copy_to_bytes(count))).is_err());
        }
        assert_eq!(buffer.buffer(), b"cdefgh");
        assert_eq!(
            (
                buffer.buffer().as_ptr(),
                buffer.consumed,
                (buffer.consumed + buffer.remaining),
                buffer.buf.len(),
                buffer.capacity(),
            ),
            before
        );
        assert!(BytesBuf::new().copy_to_bytes(0).is_empty());
    }

    #[test]
    fn reclaim_of_an_empty_view_discards_initialized_tail() {
        let mut slab = BytesBuf::with_capacity(8192);
        slab.extend_from_slice(&vec![0xa5; 2000]);
        drop(slab.split_to(1500));
        slab.clear();
        assert!(slab.try_reclaim(8192));
        assert!(slab.buffer().is_empty());
        assert!(slab.buf.is_empty());
        assert_eq!(slab.spare_len(), 0);
        assert_eq!(slab.spare(), 8192);
        assert_eq!(slab.capacity(), 8192);
        slab.extend_from_slice(b"next");
        assert_eq!(slab.buffer(), b"next");
        assert_eq!(slab.buf.len(), 4);
    }

    #[test]
    fn reserve_preserves_input_after_shared_prefix_is_uninitialized() {
        let mut buffer = BytesBuf::with_capacity(128);
        buffer.extend_from_slice(&[b'e'; 128]);
        let mut prefix = buffer.split_to(64);
        assert_eq!(buffer.capacity(), 64);
        // Previously split bytes need not remain initialized after their owner
        // drops. Reclaiming storage must not expose that region as initialized.
        prefix.clear();
        prefix.spare_capacity_mut().fill(MaybeUninit::uninit());
        drop(prefix);
        buffer.reserve(64);
        assert!(buffer.spare() >= 64);
        assert_eq!(buffer.buffer(), &[b'e'; 64]);
        assert_eq!(buffer.buf.len(), 64);
        let spare = buffer.spare();
        buffer.try_init(0, spare);
        buffer.read_from(&mut &b"ij"[..]).unwrap();
        assert_eq!(&buffer.buffer()[..64], &[b'e'; 64]);
        assert_eq!(&buffer.buffer()[64..], b"ij");
    }

    #[test]
    fn reserved_capacity_is_separate_from_initialized_spare() {
        let mut buffer = BytesBuf::with_capacity(8);
        buffer.extend_from_slice(b"ab");
        let spare = buffer.spare();
        buffer.try_init(0, spare);
        assert_eq!(buffer.filled(), 2);
        assert_eq!(buffer.remaining(), 2);
        buffer.reserve(16);
        assert_eq!(buffer.buf.len(), 2);
        assert_eq!(buffer.spare_len(), 0);
        assert!(buffer.spare() >= 16);
        buffer.try_init(0, 6);
        assert_eq!(buffer.spare_len(), 6);
        buffer.buf[buffer.consumed + buffer.remaining..].copy_from_slice(b"cdefgh");
        assert_eq!(buffer.spare_len(), 6);
        let spare = buffer.buf.spare_capacity_mut();
        // Safe callers may leave these bytes uninitialized. Neither
        // remaining data nor the initialized tail may expose them.
        spare.fill(MaybeUninit::uninit());
        spare[0].write(b'i');
        spare[1].write(b'j');
        assert_eq!(buffer.buffer(), b"ab");
        assert_eq!(&buffer.buf[buffer.consumed + buffer.remaining..], b"cdefgh");
        buffer.extend_from_slice(b"cdefghij");
        assert_eq!(buffer.buffer(), b"abcdefghij");

        assert_eq!(buffer.read_from(&mut &b"k"[..]).unwrap(), 1);
        assert_eq!(buffer.buffer(), b"abcdefghijk");
        buffer.consume(3);
        assert_eq!(buffer.filled(), 11);
        assert_eq!(buffer.remaining(), 8);
        assert_eq!(Buf::remaining(&buffer), 8);
        if cfg!(feature = "nightly") {
            assert_eq!(buffer.buf.len(), 11);
            assert_eq!(buffer.spare_len(), 0);
        } else {
            assert_eq!(buffer.buf.len(), buffer.capacity());
            assert_eq!(buffer.spare_len(), buffer.spare());
        }
    }

    #[test]
    fn reclamation_handles_poisoned_prefixes_with_empty_and_consumed_input() {
        for split in 1..=8 {
            for consumed in 0..=8 - split {
                let mut buffer = BytesBuf::with_capacity(8);
                buffer.extend_from_slice(b"abcdefgh");
                let mut prefix = buffer.split_to(split);
                prefix.clear();
                prefix.spare_capacity_mut().fill(MaybeUninit::uninit());
                drop(prefix);
                buffer.consume(consumed);

                // Reclamation may fail when moving live bytes costs too much.
                // Either result must keep remaining input and initialized spare
                // space valid.
                buffer.try_reclaim(split);
                assert_eq!(buffer.buffer(), &b"abcdefgh"[split + consumed..]);
                // Read every initialized spare byte so Miri can check it,
                // including when no input remains to inspect.
                std::hint::black_box(
                    buffer.buf[buffer.consumed + buffer.remaining..]
                        .iter()
                        .map(|&b| u64::from(b))
                        .sum::<u64>(),
                );
                buffer.extend_from_slice(b"!");
                let mut expected = b"abcdefgh"[split + consumed..].to_vec();
                expected.push(b'!');
                assert_eq!(buffer.buffer(), expected);
            }
        }
    }

    #[test]
    fn reserve_overflow_preserves_data_after_discarding_initialized_tail() {
        for shared in [false, true] {
            let mut buffer = BytesBuf::with_capacity(8);
            buffer.extend_from_slice(b"abcdef");
            let spare = buffer.spare();
            buffer.try_init(0, spare);
            buffer.buf[buffer.consumed + buffer.remaining..].copy_from_slice(b"XY");
            let owned = shared.then(|| buffer.split_to(1));
            buffer.consume(if shared { 1 } else { 2 });

            let address = buffer.buffer().as_ptr();
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.reserve(usize::MAX))).is_err());
            assert_eq!(buffer.consumed(), 0);
            assert_eq!((buffer.consumed() + buffer.remaining()), 4);
            assert_eq!(buffer.buffer().as_ptr(), address);
            assert_eq!(buffer.buffer(), b"cdef");
            assert_eq!(buffer.buf.len(), 4);
            assert_eq!(buffer.spare_len(), 0);
            assert!(buffer.buffer_size >= buffer.capacity());
            buffer.extend_from_slice(b"gh");
            assert_eq!(buffer.buffer(), b"cdefgh");
            if let Some(owned) = owned {
                assert_eq!(&owned[..], b"a");
            }
        }
    }

    #[test]
    fn small_consumption_does_not_repeatedly_shift_the_remaining_data() {
        for initialized in [false, true] {
            let mut buffer = BytesBuf::with_capacity(128);
            if initialized {
                buffer.try_init(0, 128);
            }
            buffer.extend_from_slice(&[0x55; 128]);
            buffer.consume(1);
            buffer.reserve(1);
            buffer.extend_from_slice(&[0x55]);
            let capacity = buffer.capacity();
            let address = buffer.buffer().as_ptr();
            assert!(buffer.spare() >= 64);

            for consumed in 1..=64 {
                buffer.consume(1);
                buffer.reserve(1);
                buffer.extend_from_slice(&[0x55]);
                assert_eq!(buffer.buffer().as_ptr(), address.wrapping_add(consumed));
                assert_eq!(buffer.capacity(), capacity);
                assert_eq!(buffer.buffer(), &[0x55; 128]);
            }
        }
    }

    #[test]
    fn try_reclaim_defers_small_prefixes_without_losing_data() {
        for retain in [false, true] {
            let mut buffer = BytesBuf::with_capacity(16);
            buffer.extend_from_slice(b"0123456789abcdef");
            let held = retain.then(|| buffer.split_to(4));
            buffer.consume(1);
            let address = buffer.buffer().as_ptr();
            let expected = buffer.buffer().to_vec();
            assert!(!buffer.try_reclaim(1));
            assert_eq!(buffer.buffer(), expected);
            assert_eq!(buffer.buffer().as_ptr(), address);
            assert_eq!(buffer.spare(), 0);

            // Consuming more data makes the next reclamation worthwhile.
            buffer.consume(buffer.remaining() / 2 + 1);
            let expected = buffer.buffer().to_vec();
            assert!(buffer.try_reclaim(1));
            assert_eq!(buffer.buffer(), expected);
            if let Some(held) = held {
                assert_eq!(&held[..], b"0123");
            }
        }
    }

    #[test]
    fn reserve_and_try_reclaim_keep_existing_space_unchanged() {
        for initialized in [false, true] {
            for consumed in [0, 2, 6] {
                let mut buffer = BytesBuf::with_capacity(16);
                buffer.extend_from_slice(b"abcdef");
                if initialized {
                    let spare = buffer.spare();
                    buffer.try_init(0xa5, spare);
                }
                buffer.consume(consumed);
                let address = buffer.buffer().as_ptr();
                let state = (
                    buffer.consumed,
                    (buffer.consumed + buffer.remaining),
                    buffer.buf.len(),
                    buffer.capacity(),
                );
                let contents = buffer.buf.to_vec();
                for additional in [0, 1, buffer.spare()] {
                    for reclaim in [false, true] {
                        if reclaim {
                            assert!(buffer.try_reclaim(additional));
                        } else {
                            buffer.reserve(additional);
                        }
                        assert_eq!(buffer.buffer().as_ptr(), address);
                        assert_eq!(
                            (
                                buffer.consumed,
                                (buffer.consumed + buffer.remaining),
                                buffer.buf.len(),
                                buffer.capacity()
                            ),
                            state
                        );
                        assert_eq!(buffer.buf.as_ref(), contents);
                    }
                }
            }
        }
    }

    #[test]
    fn try_reclaim_recovers_released_splits_without_exposing_their_uninitialized_bytes() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.extend_from_slice(b"0123456789abcdef");
        let address = buffer.buffer().as_ptr();
        let mut prefix = buffer.split_to(8);
        prefix.clear();
        prefix.spare_capacity_mut().fill(MaybeUninit::uninit());
        drop(prefix);
        buffer.consume(1);

        assert!(buffer.try_reclaim(9));
        assert_eq!(buffer.buffer(), b"9abcdef");
        assert_eq!(buffer.buffer().as_ptr(), address);
        assert_eq!(buffer.capacity(), 16);
        assert_eq!(buffer.spare(), 9);
        assert_eq!(buffer.spare_len(), 0);
        buffer.try_init(0xa5, 9);
        assert_eq!(
            &buffer.buf[buffer.consumed + buffer.remaining..],
            &[0xa5; 9]
        );
        buffer.extend_from_slice(b"gh");
        assert_eq!(buffer.buffer(), b"9abcdefgh");
    }

    #[test]
    fn failed_try_reclaim_preserves_data_and_discards_initialized_tail() {
        for shared in [false, true] {
            for additional in [16, isize::MAX as usize, usize::MAX] {
                let mut buffer = BytesBuf::with_capacity(8);
                buffer.extend_from_slice(b"abcdef");
                buffer.try_init(0xa5, 2);
                let retained = shared.then(|| buffer.split_to(1));
                buffer.consume(if shared { 1 } else { 2 });

                assert!(!buffer.try_reclaim(additional));
                assert_eq!(buffer.buffer(), b"cdef");
                assert_eq!(buffer.consumed(), 0);
                assert_eq!(buffer.buf.len(), 4);
                assert_eq!(buffer.spare_len(), 0);
                assert!(buffer.buffer_size >= buffer.capacity());
                buffer.extend_from_slice(b"gh");
                assert_eq!(buffer.buffer(), b"cdefgh");
                if let Some(retained) = retained {
                    assert_eq!(&retained[..], b"a");
                }
            }
        }
        let mut empty = BytesBuf::new();
        assert!(empty.try_reclaim(0));
        assert!(!empty.try_reclaim(1));
        assert_eq!(empty.capacity(), 0);
    }

    #[test]
    fn reserve_growth_preserves_data_with_released_and_retained_splits() {
        for retain in [false, true] {
            let mut buffer = BytesBuf::with_capacity(16);
            buffer.extend_from_slice(b"0123456789abcdef");
            let prefix = buffer.split_to(4);
            let retained = if retain {
                Some(prefix)
            } else {
                drop(prefix);
                None
            };
            buffer.consume(2);
            buffer.reserve(100);
            assert_eq!(buffer.buffer(), b"6789abcdef");
            assert!(buffer.spare() >= 100);
            assert_eq!(buffer.consumed(), 0);
            if let Some(prefix) = retained {
                assert_eq!(&prefix[..], b"0123");
            }

            buffer.extend_from_slice(&[b'!'; 100]);
            assert_eq!(&buffer.buffer()[..10], b"6789abcdef");
            assert_eq!(&buffer.buffer()[10..], &[b'!'; 100]);
            let buf: Vec<u8> = buffer.buf.freeze().into();
            assert_eq!(&buf[..10], b"6789abcdef");
            assert_eq!(&buf[10..], &[b'!'; 100]);
        }
    }

    #[test]
    fn reserve_allocates_when_compact_cannot_satisfy_the_request() {
        // With three bytes remaining, compacting can supply at most five spare
        // bytes.
        for additional in [5, 6, 32] {
            let mut buffer = BytesBuf::with_capacity(8);
            buffer.extend_from_slice(b"abcdef");
            let spare = buffer.spare();
            buffer.try_init(0, spare);
            buffer.buf[buffer.consumed + buffer.remaining..].copy_from_slice(b"XY");
            buffer.consume(3);
            buffer.reserve(additional);
            assert_eq!(buffer.buffer(), b"def");
            assert!(buffer.spare() >= additional);
            if additional == 5 {
                assert_eq!(buffer.consumed(), 0);
                assert_eq!((buffer.consumed() + buffer.remaining()), 3);
                assert_eq!(buffer.capacity(), 8);
                assert_eq!(&buffer.buf[buffer.consumed + buffer.remaining..], b"defXY");
                assert_eq!(buffer.spare_len(), 5);
            } else {
                assert_eq!(buffer.consumed(), 0);
                assert_eq!((buffer.consumed() + buffer.remaining()), 3);
                assert_eq!(buffer.buf.len(), 3);
                assert_eq!(buffer.spare_len(), 0);
            }
            buffer.extend_from_slice(b"gh");
            assert_eq!(buffer.buffer(), b"defgh");
        }
    }

    #[cfg(not(feature = "nightly"))]
    #[test]
    fn write_init_buf_initializes_only_missing_space_and_reuses_it() {
        struct Inspect<'a>(&'a [u8], &'a [u8]);
        impl Read for Inspect<'_> {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                assert_eq!(dst, self.0);
                dst[..self.1.len()].copy_from_slice(self.1);
                Ok(self.1.len())
            }

            #[cfg(feature = "nightly")]
            fn read_buf(&mut self, _: io::BorrowedCursor<'_, u8>) -> io::Result<()> {
                panic!("the initialized path must use Read::read");
            }
        }

        let mut buffer = BytesBuf::with_capacity(8);
        buffer.extend_from_slice(b"ab");
        buffer.try_init(b'x', 2);
        buffer.make_room();
        let (result, count) =
            allocations(|| buffer.write_init_buf(&mut Inspect(b"xx\0\0\0\0", b"cd")));
        assert_eq!(result.unwrap(), 2);
        assert_eq!(count, 0);
        assert_eq!(buffer.buffer(), b"abcd");
        assert_eq!(buffer.spare_len(), buffer.spare());
        buffer.make_room();
        assert_eq!(
            buffer
                .write_init_buf(&mut Inspect(b"\0\0\0\0", b"ef"))
                .unwrap(),
            2
        );
        buffer.consume(6);
        buffer.make_room();
        assert_eq!(
            buffer
                .write_init_buf(&mut Inspect(b"abcdef\0\0", b"next"))
                .unwrap(),
            4
        );
        assert_eq!(buffer.buffer(), b"next");

        let mut empty = BytesBuf::new();
        empty.make_room();
        assert_eq!(empty.write_init_buf(&mut &b"x"[..]).unwrap(), 1);
        assert_eq!(empty.buffer(), b"x");
    }

    #[cfg(not(feature = "nightly"))]
    #[test]
    fn write_init_buf_commits_only_valid_successful_reads() {
        struct Source {
            outcome: usize,
            calls: usize,
        }
        impl Read for Source {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                assert!(dst.len() >= 2);
                // Also inspect the complete destination so Miri checks that
                // every byte lent to an arbitrary Read is initialized.
                std::hint::black_box(dst.iter().fold(0u8, |sum, &byte| sum ^ byte));
                dst[..2].fill(0xa5);
                match self.outcome {
                    0 => Ok(0),
                    1 => Ok(2),
                    2 => Err(io::ErrorKind::Interrupted.into()),
                    3 => Ok(dst.len() + 1),
                    4 => Ok(usize::MAX),
                    _ => panic!("source panicked after writing"),
                }
            }
        }

        for (capacity, filled, consumed, split) in [(16, 6, 4, 0), (64, 40, 0, 0), (64, 48, 0, 8)] {
            for outcome in 0..6 {
                let mut buffer = BytesBuf::with_capacity(capacity);
                buffer.extend_from_slice(&vec![0x55; filled]);
                let retained = buffer.split_to(split);
                buffer.consume(consumed);
                buffer.make_room();
                let mut expected = vec![0x55; filled - split - consumed];
                let mut source = Source { outcome, calls: 0 };
                let result = catch_unwind(AssertUnwindSafe(|| buffer.write_init_buf(&mut source)));
                assert_eq!(source.calls, 1);
                match outcome {
                    0 => assert_eq!(result.unwrap().unwrap(), 0),
                    1 => {
                        assert_eq!(result.unwrap().unwrap(), 2);
                        expected.extend_from_slice(&[0xa5; 2]);
                    }
                    2 => assert_eq!(
                        result.unwrap().unwrap_err().kind(),
                        io::ErrorKind::Interrupted
                    ),
                    _ => assert!(result.is_err()),
                }
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(buffer.spare_len(), buffer.spare());
                buffer.make_room();
                assert_eq!(buffer.write_init_buf(&mut &b"!"[..]).unwrap(), 1);
                expected.push(b'!');
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(&retained[..], vec![0x55; split]);
            }
        }
    }

    #[cfg(not(feature = "nightly"))]
    #[test]
    fn write_init_buf_initializes_reclaimed_split_space() {
        struct Inspect;
        impl Read for Inspect {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                assert_eq!(dst, &[0; 32]);
                dst[..2].copy_from_slice(b"yy");
                Ok(2)
            }
        }
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let mut prefix = buffer.split_to(32);
        prefix.clear();
        prefix.spare_capacity_mut()[..32].fill(MaybeUninit::uninit());
        drop(prefix);
        buffer.make_room();
        assert_eq!(buffer.write_init_buf(&mut Inspect).unwrap(), 2);
        assert_eq!(&buffer.buffer()[..32], &[b'x'; 32]);
        assert_eq!(&buffer.buffer()[32..], b"yy");
        assert_eq!(buffer.spare_len(), buffer.spare());
    }

    #[test]
    fn read_from_commits_only_successful_reads_and_allows_retry() {
        struct Source(usize);
        impl Read for Source {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                assert!(dst.len() >= 2);
                dst[..2].fill(0xa5);
                match self.0 {
                    0 => Ok(0),
                    1 => Ok(2),
                    2 => Err(io::ErrorKind::Interrupted.into()),
                    3 => Ok(dst.len() + 1),
                    4 => Ok(usize::MAX),
                    _ => panic!("source panicked after writing"),
                }
            }
        }
        // Initialized and uninitialized tails, growth, and growth while an
        // owned prefix remains alive.
        for (capacity, filled, consumed, split, initialized) in [
            (16, 6, 4, 0, false),
            (16, 6, 4, 0, true),
            (64, 40, 0, 0, false),
            (64, 48, 0, 8, false),
        ] {
            for outcome in 0..6 {
                let mut buffer = BytesBuf::with_capacity(capacity);
                buffer.extend_from_slice(&vec![0x55; filled]);
                let retained = buffer.split_to(split);
                buffer.consume(consumed);
                if initialized {
                    buffer.try_init(0, buffer.spare());
                }
                let mut expected = vec![0x55; filled - split - consumed];
                let mut source = Source(outcome);
                let result = catch_unwind(AssertUnwindSafe(|| buffer.read_from(&mut source)));
                match outcome {
                    0 => assert_eq!(result.unwrap().unwrap(), 0),
                    1 => {
                        assert_eq!(result.unwrap().unwrap(), 2);
                        expected.extend_from_slice(&[0xa5; 2]);
                    }
                    2 => assert_eq!(
                        result.unwrap().unwrap_err().kind(),
                        io::ErrorKind::Interrupted
                    ),
                    // Both configurations panic on excessive counts; the
                    // final outcome panics in Read itself.
                    _ => assert!(result.is_err()),
                }
                assert_eq!(buffer.buffer(), expected);
                if !cfg!(feature = "nightly") || initialized || outcome < 3 {
                    assert_eq!(buffer.spare_len(), buffer.spare());
                } else {
                    assert_eq!(buffer.spare_len(), 0);
                }
                assert_eq!(buffer.read_from(&mut &b"!"[..]).unwrap(), 1);
                expected.push(b'!');
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(buffer.read_from(&mut io::empty()).unwrap(), 0);
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(&retained[..], vec![0x55; split]);
            }
        }
    }

    #[test]
    fn read_from_reuses_prepared_space_without_initializing_it() {
        let mut buffer = BytesBuf::with_capacity(8);
        buffer.extend_from_slice(b"ab");
        buffer.try_init(b'x', buffer.spare());
        struct Inspect<'a>(&'a [u8], &'a [u8]);
        impl Read for Inspect<'_> {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                assert_eq!(dst, self.0);
                dst[..self.1.len()].copy_from_slice(self.1);
                Ok(self.1.len())
            }
        }
        assert_eq!(
            buffer.read_from(&mut Inspect(b"xxxxxx", b"cdef")).unwrap(),
            4
        );
        assert_eq!(buffer.buffer(), b"abcdef");
        assert_eq!(buffer.capacity(), 8);
        assert_eq!(buffer.buf.len(), 8);
        assert_eq!(buffer.spare_len(), 2);
        buffer.consume(6);
        assert_eq!(
            buffer
                .read_from(&mut Inspect(b"abcdefxx", b"next"))
                .unwrap(),
            4
        );
        assert_eq!(buffer.buffer(), b"next");
    }

    #[cfg(feature = "nightly")]
    #[test]
    fn read_from_uses_the_cursor_and_discards_partial_reads_on_failure() {
        struct Source(usize);
        impl Read for Source {
            fn read_buf(&mut self, mut dst: io::BorrowedCursor<'_, u8>) -> io::Result<()> {
                // A native read_buf implementation receives spare capacity
                // without the initialization required by the read fallback.
                assert!(!dst.is_init());
                if self.0 == 0 {
                    return Ok(());
                }
                dst.append(b"cd");
                match self.0 {
                    1 => Ok(()),
                    2 => Err(io::ErrorKind::Interrupted.into()),
                    _ => panic!("source panicked after advancing"),
                }
            }
        }
        for outcome in 0..4 {
            let mut buffer = BytesBuf::with_capacity(8);
            buffer.extend_from_slice(b"ab");
            let result = catch_unwind(AssertUnwindSafe(|| buffer.read_from(&mut Source(outcome))));
            match outcome {
                0 => assert_eq!(result.unwrap().unwrap(), 0),
                1 => assert_eq!(result.unwrap().unwrap(), 2),
                2 => assert_eq!(
                    result.unwrap().unwrap_err().kind(),
                    io::ErrorKind::Interrupted
                ),
                _ => assert!(result.is_err()),
            }
            let expected: &[u8] = if outcome == 1 { b"abcd" } else { b"ab" };
            assert_eq!(buffer.buffer(), expected);
            assert_eq!(buffer.spare_len(), if outcome == 2 { 2 } else { 0 });
            assert_eq!(buffer.read_from(&mut &b"!"[..]).unwrap(), 1);
            assert_eq!(buffer.buffer(), [expected, b"!"].concat());
        }
    }

    #[test]
    fn allocate_returns_old_storage_and_prepares_new_capacity() {
        for consumed in [0, 2, 6] {
            for additional in [0, 1, 32] {
                let mut buffer = BytesBuf::with_capacity(16);
                buffer.extend_from_slice(b"--abcdef");
                let retained = buffer.split_to(2);
                buffer.try_init(b'x', 4);
                buffer.consume(consumed);
                let expected = &b"abcdef"[consumed..];
                let address = buffer.buf.as_ptr();

                let mut old = buffer.allocate(additional);
                assert_eq!(old.as_ptr(), address);
                assert_eq!(&old[..], b"abcdefxxxx");
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(buffer.consumed(), 0);
                assert!(buffer.spare() >= additional);
                assert_eq!(buffer.spare_len(), 0);

                old.fill(b'z');
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(&retained[..], b"--");
                assert_eq!(buffer.read_from(&mut &b"!"[..]).unwrap(), 1);
                assert_eq!(buffer.buffer(), [expected, b"!"].concat());
                drop(buffer);
                assert!(old.iter().all(|&byte| byte == b'z'));
            }
        }
    }

    #[test]
    fn allocate_rejects_overflow_without_changing_buffer() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.extend_from_slice(b"abcdef");
        buffer.consume(2);
        buffer.try_init(b'x', 4);
        let address = buffer.buffer().as_ptr();

        for additional in [usize::MAX, isize::MAX as usize] {
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.allocate(additional))).is_err());
            assert_eq!(buffer.buffer(), b"cdef");
            assert_eq!(buffer.buffer().as_ptr(), address);
            assert_eq!(buffer.consumed(), 2);
            assert_eq!(buffer.capacity(), 16);
            assert_eq!(&buffer.buf[buffer.consumed + buffer.remaining..], b"xxxx");
        }
    }

    #[test]
    fn try_init_only_fills_missing_space() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.extend_from_slice(b"abcdef");
        buffer.consume(2);
        let address = buffer.buffer().as_ptr();
        for (value, len, tail) in [
            (0xa5, 3, &[0xa5; 3][..]),
            (0, 1, &[0xa5; 3][..]),
            (0, 5, &[0xa5, 0xa5, 0xa5, 0, 0][..]),
        ] {
            buffer.try_init(value, len);
            assert_eq!(&buffer.buf[6..], tail);
        }
        #[cfg(debug_assertions)]
        for len in [11, usize::MAX] {
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.try_init(0, len))).is_err());
            assert_eq!(&buffer.buf[6..], &[0xa5, 0xa5, 0xa5, 0, 0]);
        }
        assert_eq!(buffer.buffer(), b"cdef");
        assert_eq!(buffer.buffer().as_ptr(), address);
        assert_eq!(buffer.capacity(), 16);
        let mut empty = BytesBuf::new();
        empty.try_init(0, 0);
        assert_eq!(empty.capacity(), 0);
    }

    #[test]
    fn mixed_operations_match_a_byte_queue() {
        for capacity in [0, 1, 8, 32] {
            let mut buffer = BytesBuf::with_capacity(capacity);
            let mut expected = Vec::new();
            let mut retained = Vec::new();
            let mut seed = 1_u64;
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as usize
            };

            for _ in 0..1000 {
                let amount = next() % 17;
                match next() % 11 {
                    0 => {
                        let bytes = vec![next() as u8; amount];
                        buffer.extend_from_slice(&bytes);
                        expected.extend_from_slice(&bytes);
                    }
                    1 => {
                        let count = amount.min(expected.len());
                        buffer.consume(count);
                        expected.drain(..count);
                    }
                    2 => {
                        let at = amount.min(expected.len());
                        buffer.advance(at);
                        expected.drain(..at);
                    }
                    3 => {
                        let at = amount.min(expected.len());
                        retained.push((
                            buffer.split_bytes(..at, 0),
                            expected.drain(..at).collect::<Vec<_>>(),
                        ));
                    }
                    4 => {
                        let at = amount.min(expected.len());
                        retained.push((buffer.split_off(at), expected.split_off(at)));
                    }
                    5 => {
                        let end = amount.min(expected.len());
                        buffer.extend_from_within(..end);
                        expected.extend_from_within(..end);
                    }
                    6 => {
                        let bytes = vec![next() as u8; amount];
                        let count = buffer.read_from(&mut bytes.as_slice()).unwrap();
                        expected.extend_from_slice(&bytes[..count]);
                    }
                    7 => buffer.reserve(amount),
                    8 => buffer.compact(),
                    9 => {
                        let start = next() % (expected.len() + 1);
                        let end = start + next() % (expected.len() - start + 1);
                        let consume = amount.min(expected.len());
                        assert_eq!(
                            buffer.take_view(start..end, Some(consume)),
                            &expected[start..end]
                        );
                        expected.drain(..consume);
                    }
                    _ => {
                        buffer.clear();
                        expected.clear();
                    }
                }
                assert!(buffer.consumed <= (buffer.consumed + buffer.remaining));
                assert!((buffer.consumed + buffer.remaining) <= buffer.buf.len());
                assert!(buffer.buf.len() <= buffer.capacity());
                assert_eq!(buffer.remaining(), expected.len());
                assert_eq!(buffer.buffer(), expected);
                assert_eq!(buffer.is_empty(), expected.is_empty());
                for (bytes, saved) in &retained {
                    assert_eq!(bytes.as_ref(), saved);
                }
            }
            drop(buffer);
            for (bytes, saved) in retained {
                assert_eq!(bytes.as_ref(), saved);
            }
        }
    }

    #[test]
    fn taking_a_view_validates_selection_and_consumption_before_advancing() {
        let data = b"abcdef";
        for start in 0..=data.len() + 1 {
            for end in 0..=data.len() + 1 {
                for consume in (0..=data.len() + 1).chain([usize::MAX]) {
                    let mut buffer = BytesBuf::with_capacity(32);
                    buffer.extend_from_slice(b"old:");
                    buffer.extend_from_slice(data);
                    buffer.advance(4);
                    let original = buffer.buffer().as_ptr();
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let view = buffer.take_view(start..end, Some(consume));
                        assert_eq!(view, &data[start..end]);
                        assert_eq!(view.as_ptr(), original.wrapping_add(start));
                    }));
                    let valid = start <= end && end <= data.len() && consume <= data.len();
                    assert_eq!(result.is_ok(), valid, "{start}..{end}, consume {consume}");
                    if valid {
                        assert_eq!(buffer.buffer(), &data[consume..]);
                    } else {
                        assert_eq!(buffer.buffer(), data);
                    }
                }
            }
        }
    }

    #[test]
    fn extend_from_within_matches_vec_for_remaining_data() {
        for capacity in [0, 4, 8, 16] {
            for initialized in [false, true] {
                for consumed in 0..=4 {
                    for start in 0..=4 - consumed {
                        for end in start..=4 - consumed {
                            let mut buffer = BytesBuf::with_capacity(capacity);
                            let input = b"a\0\xffz";
                            buffer.extend_from_slice(input);
                            if initialized {
                                buffer.try_init(0, buffer.spare());
                            }
                            buffer.consume(consumed);
                            let mut expected = input[consumed..].to_vec();

                            buffer.extend_from_within(start..end);
                            expected.extend_from_within(start..end);
                            assert_eq!(buffer.buffer(), expected);
                            assert_eq!(buffer.remaining(), expected.len());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn extend_from_within_accepts_range_bounds_and_empty_ranges() {
        let mut buffer = BytesBuf::with_capacity(0);
        buffer.extend_from_within(..);
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), 0);

        buffer.extend_from_slice(b"abc");
        buffer.consume(1);
        buffer.extend_from_within(..=0);
        assert_eq!(buffer.buffer(), b"bcb");
        buffer.extend_from_within(1..=2);
        assert_eq!(buffer.buffer(), b"bcbcb");
        buffer.extend_from_within(4..);
        assert_eq!(buffer.buffer(), b"bcbcbb");
        buffer.extend_from_within(..1);
        assert_eq!(buffer.buffer(), b"bcbcbbb");
        buffer.extend_from_within((Excluded(0), Included(1)));
        assert_eq!(buffer.buffer(), b"bcbcbbbc");

        let len = buffer.remaining();
        buffer.extend_from_within(len..len);
        assert_eq!(buffer.buffer(), b"bcbcbbbc");
        buffer.clear();
        buffer.extend_from_within(..);
        assert!(buffer.is_empty());
    }

    #[test]
    fn extend_from_within_rejects_invalid_ranges_before_mutating() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.try_init(0, buffer.spare());
        buffer.read_from(&mut &b"abcdef"[..]).unwrap();
        buffer.consume(2);
        let address = buffer.buffer().as_ptr();
        let buffered_end = buffer.consumed() + buffer.remaining();
        let capacity = buffer.capacity();

        for range in [
            (Included(3), Excluded(2)),
            (Included(0), Excluded(5)),
            (Included(5), Unbounded),
            (Included(5), Excluded(5)),
            (Unbounded, Included(usize::MAX)),
            (Excluded(usize::MAX), Unbounded),
        ] {
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.extend_from_within(range))).is_err());
            assert_eq!(buffer.buffer(), b"cdef");
            assert_eq!(buffer.buffer().as_ptr(), address);
            assert_eq!((buffer.consumed() + buffer.remaining()), buffered_end);
            assert_eq!(buffer.capacity(), capacity);
        }
        buffer.extend_from_within(..);
        assert_eq!(buffer.buffer(), b"cdefcdef");
    }

    #[test]
    fn extensions_reuse_space_and_preserve_shared_storage() {
        for capacity in [8, 32] {
            for initialized in [0, 1, 2] {
                for split in 0..3 {
                    for within in [false, true] {
                        let mut buffer = BytesBuf::with_capacity(capacity);
                        buffer.extend_from_slice(b"abcdefgh");
                        buffer.consume(2);
                        let retained = match split {
                            1 => buffer.split_to(2),
                            2 => buffer.split_off(2),
                            _ => BytesMut::new(),
                        };
                        let saved = retained.to_vec();
                        let mut expected = buffer.buffer().to_vec();
                        let init = match initialized {
                            0 => 0,
                            1 => buffer.spare().min(2),
                            _ => buffer.spare(),
                        };
                        buffer.try_init(0xa5, init);
                        for _ in 0..4 {
                            let address = buffer.buffer().as_ptr();
                            let fits = expected.len() <= buffer.spare();
                            if within {
                                buffer.extend_from_within(..);
                            } else {
                                buffer.extend_from_slice(&expected);
                            }
                            expected.extend_from_within(..);
                            assert_eq!(buffer.buffer(), expected);
                            if fits {
                                assert_eq!(buffer.buffer().as_ptr(), address);
                            }
                        }
                        // Appending from another view of the same allocation is
                        // valid.
                        buffer.extend_from_slice(&retained);
                        expected.extend_from_slice(&saved);
                        assert_eq!(buffer.buffer(), expected);
                        drop(buffer);
                        assert_eq!(&retained[..], saved);
                    }
                }
            }
        }
    }

    #[test]
    fn buf_cursor_operations_agree_with_buffered_bytes() {
        fn header<B: Buf>(input: &mut B) -> (u16, u16) {
            (input.get_u16(), input.get_u16())
        }

        let mut buffer = BytesBuf::with_capacity(16);
        buffer.try_init(0, buffer.spare());
        buffer.read_from(&mut &b"\x01\x02\x03\x04tail"[..]).unwrap();
        assert_eq!(header(&mut buffer), (0x0102, 0x0304));
        assert_eq!(buffer.chunk(), b"tail");
        assert_eq!(buffer.remaining(), 4);

        let mut tail = [0; 4];
        buffer.copy_to_slice(&mut tail);
        assert_eq!(&tail, b"tail");
        assert!(!buffer.has_remaining());
        assert!(buffer.chunk().is_empty());
        buffer.advance(0);
        assert!(buffer.chunk().is_empty());
    }

    #[test]
    fn consume_with_leaves_input_available_on_short_input_or_panic() {
        let mut buffer = BytesBuf::with_capacity(8);
        buffer.extend_from_slice(b"abcdef");
        buffer.consume(1);
        assert!(!buffer.consume_with(6, |_| panic!("must not be called")));
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                buffer.consume_with(3, |bytes| {
                    assert_eq!(bytes, b"bcd");
                    panic!("visitor panic");
                });
            }))
            .is_err()
        );
        assert_eq!(buffer.consumed(), 1);
        assert_eq!(buffer.buffer(), b"bcdef");
        assert!(buffer.consume_with(3, |bytes| assert_eq!(bytes, b"bcd")));
        assert_eq!(buffer.buffer(), b"ef");
    }

    #[test]
    fn unconsume_restores_only_bytes_still_owned_by_the_buffer() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.extend_from_slice(b"abcdefgh");
        let retained = buffer.take_bytes(1..3, Some(5));
        assert_eq!(&retained[..], b"bc");
        assert_eq!(buffer.consumed(), 2);
        buffer.unconsume(0);
        buffer.unconsume(2);
        assert_eq!(buffer.buffer(), b"defgh");
        buffer.consume(3);
        let before = (buffer.consumed(), buffer.buffer().to_vec());
        assert!(catch_unwind(AssertUnwindSafe(|| buffer.unconsume(4))).is_err());
        assert_eq!((buffer.consumed(), buffer.buffer().to_vec()), before);
        buffer.unconsume(3);
        buffer.consume(2);
        buffer.compact();
        assert!(catch_unwind(AssertUnwindSafe(|| buffer.unconsume(1))).is_err());
        assert_eq!(buffer.buffer(), b"fgh");
        assert_eq!(&retained[..], b"bc");
    }

    #[test]
    fn advance_and_consume_reject_excess_without_changing_input() {
        let mut buffer = BytesBuf::with_capacity(8);
        buffer.try_init(0, buffer.spare());
        buffer.read_from(&mut &b"abcdef"[..]).unwrap();
        buffer.consume(2);
        for count in [5, usize::MAX] {
            let consumed = buffer.consumed();
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.advance(count))).is_err());
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.consume(count))).is_err());
            assert_eq!(buffer.consumed(), consumed);
            assert_eq!(buffer.chunk(), b"cdef");
            assert_eq!(buffer.remaining(), 4);
        }
        buffer.consume(0);
        assert_eq!(buffer.chunk(), b"cdef");
        buffer.consume(4);
        assert!(buffer.is_empty());
        buffer.consume(0);
        assert!(buffer.is_empty());
        assert!(catch_unwind(AssertUnwindSafe(|| buffer.consume(1))).is_err());
        assert_eq!(buffer.consumed(), 6);

        buffer.compact();
        buffer.try_init(0, buffer.spare());
        assert_eq!(buffer.read_from(&mut &b"next"[..]).unwrap(), 4);
        assert_eq!(buffer.chunk(), b"next");
    }

    #[test]
    fn reserve_preserves_pending_input_and_makes_room_for_the_full_request() {
        for capacity in [1, 8, 16] {
            let input: Vec<_> = (0..capacity).map(|i| i as u8).collect();
            for end in 0..=input.len() {
                for start in 0..=end {
                    for additional in [0, 1, capacity / 2, capacity, capacity * 3] {
                        let mut buffer = BytesBuf::with_capacity(capacity);
                        buffer.try_init(0, buffer.spare());
                        buffer.read_from(&mut &input[..end]).unwrap();
                        buffer.advance(start);

                        buffer.reserve(additional);

                        assert_eq!(buffer.buffer(), &input[start..end]);
                        assert!(
                            buffer.spare() >= additional,
                            "capacity={capacity}, end={end}, start={start}, additional={additional}"
                        );
                        if additional != 0 {
                            let more = vec![0xff; additional];
                            buffer.try_init(0, additional);
                            assert_eq!(buffer.read_from(&mut &more[..]).unwrap(), additional);
                            let expected = [&input[start..end], &more[..]].concat();
                            assert_eq!(buffer.buffer(), expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn split_off_uses_pending_input_offsets_and_excludes_the_initialized_tail() {
        let input = b"abcdef";
        for start in 0..=input.len() {
            for at in 0..=input.len() - start {
                let mut buffer = BytesBuf::with_capacity(16);
                buffer.try_init(0, buffer.spare());
                buffer.read_from(&mut &input[..]).unwrap();
                buffer.advance(start);
                let address = buffer.buffer().as_ptr() as usize;
                let suffix = buffer.split_off(at);
                assert_eq!(buffer.buffer(), &input[start..start + at]);
                assert_eq!(buffer.remaining(), at);
                assert_eq!(&suffix[..], &input[start + at..]);
                if !suffix.is_empty() {
                    assert_eq!(suffix.as_ptr() as usize, address + at);
                }
            }
        }
        let mut empty = BytesBuf::with_capacity(1);
        assert!(empty.split_off(0).is_empty());
        assert!(empty.is_empty());
        empty.reserve(1);
        empty.try_init(0, 1);
        assert_eq!(empty.read_from(&mut &b"x"[..]).unwrap(), 1);
        assert_eq!(empty.buffer(), b"x");
    }

    #[test]
    fn split_off_rejects_indices_past_input_before_changing_the_window() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.try_init(0, buffer.spare());
        buffer.read_from(&mut &b"abcdef"[..]).unwrap();
        buffer.advance(2);
        for at in [5, usize::MAX] {
            assert!(catch_unwind(AssertUnwindSafe(|| buffer.split_off(at))).is_err());
            assert_eq!(buffer.buffer(), b"cdef");
        }
        assert_eq!(&buffer.split_off(2)[..], b"ef");
        assert_eq!(buffer.buffer(), b"cd");
    }

    #[test]
    fn reserve_reclaims_released_storage_without_allocating() {
        let mut buffer = BytesBuf::with_capacity(16);
        buffer.extend_from_slice(b"0123456789abcdef");
        let address = buffer.buffer().as_ptr();
        drop(buffer.split_to(12));
        buffer.consume(1);

        let (_, count) = allocations(|| {
            buffer.reserve(13);
        });
        assert_eq!(count, 0);
        assert_eq!(buffer.buffer(), b"def");
        assert_eq!(buffer.buffer().as_ptr(), address);
        assert_eq!(buffer.capacity(), 16);
        assert_eq!(buffer.spare(), 13);
    }

    #[test]
    fn reclaim_does_not_allocate_on_success_or_failure() {
        for retain in [false, true] {
            for split in [0, 4, 8] {
                for consumed in [0, 2, 8] {
                    for additional in [0, 1, 8, usize::MAX] {
                        let mut buffer = BytesBuf::with_capacity(16);
                        buffer.extend_from_slice(b"0123456789abcdef");
                        let prefix = (split != 0).then(|| buffer.split_to(split));
                        let retained = if retain {
                            prefix
                        } else {
                            drop(prefix);
                            None
                        };
                        buffer.consume(consumed);
                        let expected = buffer.buffer().to_vec();

                        let (reclaimed, count) = allocations(|| buffer.try_reclaim(additional));
                        assert_eq!(count, 0);
                        assert_eq!(buffer.buffer(), expected);
                        if reclaimed {
                            assert!(buffer.spare() >= additional);
                        }
                        if let Some(retained) = retained {
                            assert_eq!(&retained[..], &b"0123456789abcdef"[..split]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn take_views_accept_ranges_without_copying() {
        fn check<I: std::ops::RangeBounds<usize> + Clone>(range: I, start: usize, end: usize) {
            for consume in [None].into_iter().chain((0..=6).map(Some)) {
                let mut buffer = BytesBuf::with_capacity(32);
                buffer.extend_from_slice(b"old:abcdef");
                buffer.consume(4);
                let address = buffer.buffer().as_ptr();
                let view = buffer.take_view(range.clone(), consume);
                assert_eq!(view, &b"abcdef"[start..end]);
                assert_eq!(view.as_ptr(), address.wrapping_add(start));
                assert_eq!(buffer.buffer(), &b"abcdef"[consume.unwrap_or(end)..]);
            }
        }
        check(.., 0, 6);
        check(2.., 2, 6);
        check(..4, 0, 4);
        check(..=3, 0, 4);
        check(1..=3, 1, 4);
        check(1..4, 1, 4);
        check(6.., 6, 6);
        check(..0, 0, 0);
        check(
            (std::ops::Bound::Excluded(0), std::ops::Bound::Included(3)),
            1,
            4,
        );
    }

    #[test]
    fn take_view_rejects_invalid_slice_ranges_without_consuming_input() {
        fn check(range: impl std::ops::RangeBounds<usize>, consume: usize) {
            let mut buffer = BytesBuf::with_capacity(32);
            let spare = buffer.spare();
            buffer.try_init(0, spare);
            buffer.read_from(&mut &b"old:abcdef"[..]).unwrap();
            buffer.consume(4);
            let address = buffer.buffer().as_ptr();
            let consumed = buffer.consumed();
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    buffer.take_view(range, Some(consume));
                }))
                .is_err()
            );
            assert_eq!(buffer.consumed(), consumed);
            assert_eq!(buffer.buffer(), b"abcdef");
            assert_eq!(buffer.buffer().as_ptr(), address);
        }
        check(..=usize::MAX, 1);
        check(..=6, 1);
        check((Excluded(usize::MAX), Unbounded), 1);
    }

    struct Tail(usize);

    impl std::ops::Index<Tail> for [u8] {
        type Output = [u8];

        fn index(&self, index: Tail) -> &Self::Output {
            &self[index.0..]
        }
    }

    impl std::ops::RangeBounds<usize> for Tail {
        fn start_bound(&self) -> std::ops::Bound<&usize> {
            std::ops::Bound::Included(&self.0)
        }

        fn end_bound(&self) -> std::ops::Bound<&usize> {
            std::ops::Bound::Unbounded
        }
    }

    #[test]
    fn custom_indices_and_bounds_work_for_views_and_appending_across_reservation() {
        for capacity in [0, 8, 32] {
            let mut buffer = BytesBuf::with_capacity(capacity);
            buffer.extend_from_slice(b"old:abcdef");
            buffer.consume(4);
            let address = buffer.buffer().as_ptr();
            let view = buffer.take_view(Tail(2), Some(1));
            assert_eq!(view, b"cdef");
            assert_eq!(view.as_ptr(), address.wrapping_add(2));
            assert_eq!(buffer.buffer(), b"bcdef");
            buffer.extend_from_within(Tail(2));
            assert_eq!(buffer.buffer(), b"bcdefdef");
            buffer.extend_from_within(Tail(buffer.remaining()));
            assert_eq!(buffer.buffer(), b"bcdefdef");
        }
    }

    #[test]
    fn reclaimed_split_storage_can_be_filled_and_read_again() {
        for capacity in [256, 1024] {
            let mut buffer = BytesBuf::with_capacity(capacity);
            buffer.extend_from_slice(&vec![b'x'; capacity]);
            drop(buffer.split_to(capacity - 128));
            assert_eq!(buffer.capacity(), 128);
            assert_eq!(buffer.buffer_size, capacity);
            assert!(buffer.try_reclaim(1));
            assert_eq!(buffer.capacity(), capacity);
            assert_eq!(buffer.buffer_size, capacity);
            buffer.extend_from_slice(&vec![b'y'; buffer.spare()]);
            assert_eq!(buffer.remaining, capacity);
            assert_eq!(buffer.spare(), 0);

            let expected = buffer.buffer().to_vec();
            let mut input = &b"!"[..];
            assert_eq!(buffer.read_from(&mut input).unwrap(), 1);
            assert!(input.is_empty());
            assert_eq!(&buffer.buffer()[..expected.len()], expected);
            assert_eq!(&buffer.buffer()[expected.len()..], b"!");
            assert_eq!(
                buffer.buf.len(),
                if cfg!(feature = "nightly") {
                    capacity + 1
                } else {
                    buffer.capacity()
                }
            );
            assert_eq!(buffer.buffer_size, buffer.capacity());
        }
    }

    #[test]
    fn clearing_or_consuming_all_input_reuses_storage() {
        for clear in [false, true] {
            let mut buffer = BytesBuf::with_capacity(64);
            buffer.extend_from_slice(b"old");
            buffer.try_init(0xa5, buffer.spare());
            let address = buffer.buf.as_ptr();
            if clear {
                buffer.clear();
            } else {
                buffer.consume(3);
            }
            assert!(buffer.is_empty());
            assert_eq!(&buffer.buf[..3], b"old");
            assert!(buffer.buf[3..].iter().all(|&byte| byte == 0xa5));
            assert_eq!(buffer.read_from(&mut &b"new"[..]).unwrap(), 3);
            assert_eq!(buffer.buffer(), b"new");
            assert_eq!(buffer.buf.as_ptr(), address);
            assert_eq!(buffer.capacity(), 64);
        }
    }

    #[test]
    fn make_room_compacts_consumed_space_or_grows_above_half_full() {
        for initialized in [false, true] {
            for (filled, consumed, grows) in [
                (0, 0, false),
                (1, 0, false),
                (31, 0, false),
                (32, 0, false),
                (33, 0, true),
                (48, 0, true),
                (63, 0, true),
                (64, 0, true),
                (40, 32, false),
                (63, 40, false),
                (64, 32, false),
                (64, 64, false),
            ] {
                let mut buffer = BytesBuf::with_capacity(64);
                buffer.extend_from_slice(&vec![0x5a; filled]);
                buffer.consume(consumed);
                if initialized {
                    buffer.try_init(0xa5, buffer.spare());
                }
                let address = buffer.buf.as_ptr();
                buffer.make_room();
                if !grows {
                    assert_eq!(buffer.capacity(), 64);
                    assert_eq!(buffer.buf.as_ptr(), address);
                } else {
                    assert!(buffer.capacity() >= 128);
                }
                assert_eq!(buffer.buffer_size, buffer.capacity());
                assert_eq!(buffer.buffer(), vec![0x5a; filled - consumed]);
                assert!(buffer.spare() >= 32);
            }
        }
    }

    #[test]
    fn make_room_reuses_capacity_across_refills() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let address = buffer.buf.as_ptr();
        for _ in 0..3 {
            buffer.consume(36);
            buffer.make_room();
            assert_eq!(buffer.capacity(), 64);
            assert_eq!(buffer.buf.as_ptr(), address);
            assert_eq!(buffer.buffer(), &[b'x'; 28]);
            assert!(buffer.spare() >= 32);
            buffer.extend_from_slice(&[b'x'; 36]);
        }
    }

    #[test]
    fn exhausted_views_use_the_recorded_growth_size() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[0x55; 64]);
        buffer.make_room();
        assert!(buffer.capacity() >= 128);
        let grown = buffer.buffer_size;
        assert_eq!(grown, buffer.capacity());
        let rest = buffer.spare();
        buffer.extend_from_slice(&vec![0x66; rest]);
        let retained = buffer.split_to(buffer.remaining());
        assert_eq!(buffer.capacity(), 0);
        buffer.make_room();
        assert!(buffer.capacity() >= grown.div_ceil(2));
        assert_eq!(buffer.buffer_size, grown);
        assert_eq!(&retained[..64], &[0x55; 64]);
        assert_eq!(&retained[64..], vec![0x66; rest]);
    }

    // Former public documentation examples stay executable inside this private module.
    #[test]
    fn example_buffer_reuses_consumed_storage() {
        let mut buffer = BytesBuf::with_capacity(8);
        buffer.extend_from_slice(b"abcdef");

        let view = buffer.take_view(..4, None);
        assert_eq!(view, b"abcd");
        assert_eq!(buffer.buffer(), b"ef");

        buffer.extend_from_slice(b"ghij");
        assert_eq!(buffer.buffer(), b"efghij");
        assert_eq!(buffer.capacity(), 8);
    }

    #[test]
    fn example_clear() {
        let mut buf = BytesBuf::with_capacity(32);
        buf.extend_from_slice(b"hello");
        let capacity = buf.capacity();
        buf.clear();

        assert!(buf.is_empty());
        assert_eq!(buf.capacity(), capacity);
    }

    #[test]
    fn example_buffer() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello world");
        buf.consume(6);

        assert_eq!(buf.buffer(), b"world");
    }

    #[test]
    fn example_split_bytes() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"<hello>tail");
        let bytes = buf.take_bytes(1..6, Some(7));

        assert_eq!(&bytes[..], b"hello");
        assert_eq!(buf.buffer(), b"tail");
    }

    #[test]
    fn example_take_view() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello world");
        let view = buf.take_view(6..11, Some(6));

        assert_eq!(view, b"world");
        assert_eq!(buf.buffer(), b"world");
    }

    #[test]
    fn example_consume() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello world");
        buf.consume(6);
        assert_eq!(buf.buffer(), b"world");

        buf.consume(5);
        assert!(buf.is_empty());
    }

    #[test]
    fn example_consume_with() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"abc");
        let mut prefix = [0; 2];
        assert!(buf.consume_with(2, |bytes| prefix.copy_from_slice(bytes)));
        assert_eq!(&prefix, b"ab");
        assert_eq!(buf.buffer(), b"c");
        assert!(!buf.consume_with(2, |_| unreachable!()));
    }

    #[test]
    fn example_unconsume() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"abc");
        buf.consume(2);
        buf.unconsume(1);
        assert_eq!(buf.buffer(), b"bc");
    }

    #[test]
    fn example_compact() {
        let mut buf = BytesBuf::with_capacity(16);
        buf.extend_from_slice(b"hello world");
        buf.consume(6);
        assert_eq!(buf.spare(), 5);

        buf.compact();

        assert_eq!(buf.buffer(), b"world");
        assert_eq!(buf.spare(), 11);
    }

    #[test]
    fn example_reserve() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"old:hello");
        buf.consume(4);
        buf.reserve(64);

        assert_eq!(buf.buffer(), b"hello");
        assert!(buf.spare() >= 64);
        buf.extend_from_slice(b" world");
        assert_eq!(buf.buffer(), b"hello world");
    }

    #[test]
    fn example_try_reclaim() {
        let mut buf = BytesBuf::with_capacity(8);
        buf.extend_from_slice(b"abcdefgh");
        buf.consume(4);

        assert!(buf.try_reclaim(2));
        assert_eq!(buf.buffer(), b"efgh");
        assert_eq!(buf.capacity(), 8);

        buf.consume(1);
        assert!(!buf.try_reclaim(usize::MAX));
        assert_eq!(buf.buffer(), b"fgh");
    }

    #[test]
    fn example_split_to() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello world");
        let first = buf.split_to(5);

        assert_eq!(&first[..], b"hello");
        assert_eq!(buf.buffer(), b" world");
    }

    #[test]
    fn example_split_off() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello world");
        let second = buf.split_off(5);

        assert_eq!(buf.buffer(), b"hello");
        assert_eq!(&second[..], b" world");
    }

    #[test]
    fn example_extend_from_slice() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello");
        buf.extend_from_slice(b" world");

        assert_eq!(buf.buffer(), b"hello world");
    }

    #[test]
    fn example_extend_from_within() {
        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"old:abc");
        buf.consume(4);
        buf.extend_from_within(1..3);

        assert_eq!(buf.buffer(), b"abcbc");
    }

    #[test]
    fn example_copy_to_bytes() {
        use bytes::Buf;

        let mut buf = BytesBuf::new();
        buf.extend_from_slice(b"hello world");
        let bytes = buf.copy_to_bytes(5);

        assert_eq!(&bytes[..], b"hello");
        assert_eq!(buf.buffer(), b" world");
    }
}
