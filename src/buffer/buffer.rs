//! Buffer access for space-management policies.

use bytes::Buf;

use super::BytesBuf;

/// A borrowed view for inspecting and managing buffer space.
///
/// Use [`compact`](Self::compact) to reuse consumed space,
/// [`reserve`](Self::reserve) to allow growth, or
/// [`try_reclaim`](Self::try_reclaim) to reuse existing byte storage.
///
/// The current capacity contains consumed bytes, remaining data, and append space:
///
/// ```text
/// +----------+-----------+-----------+----------------+
/// | consumed | remaining | spare_len | spare_capacity |
/// +----------+-----------+-----------+----------------+
///            |   data    |
/// | consumed + remaining |
///                        |          spare()           |
/// |        initialized length        |
/// |                    capacity()                     |
/// ```
///
/// Within [`spare`](Self::spare), `spare_len` labels bytes known to be
/// initialized, and `spare_capacity` labels the rest of the append space.
/// Both regions can receive more input. [`buffer_size`](Self::buffer_size)
/// records the largest capacity reached, which can exceed the current capacity
/// after splitting.
pub struct Buffer<'a> {
    inner: &'a mut BytesBuf,
}

impl<'a> Buffer<'a> {
    #[inline]
    pub(super) fn new(inner: &'a mut BytesBuf) -> Self {
        Self { inner }
    }

    /// Returns the number of remaining data bytes.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.inner.remaining()
    }

    /// Returns the number of consumed bytes still available for reuse.
    #[inline]
    pub fn consumed(&self) -> usize {
        self.inner.consumed()
    }

    /// Returns the current buffer capacity, including consumed space.
    ///
    /// Excludes storage held by bytes already split off from the buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Returns the largest buffer capacity recorded so far, in bytes.
    ///
    /// Splitting off bytes can reduce [`capacity`](Self::capacity) while
    /// this value retains the earlier capacity.
    #[inline]
    pub fn buffer_size(&self) -> usize {
        self.inner.buffer_size
    }

    /// Returns the number of bytes that can be appended without making room.
    ///
    /// Excludes space occupied by consumed bytes.
    #[inline]
    pub fn spare(&self) -> usize {
        self.inner.spare()
    }

    /// Reclaims consumed space for appending more data.
    ///
    /// May copy remaining data. Does not allocate.
    #[inline]
    pub fn compact(&mut self) {
        self.inner.compact();
    }

    /// Reserves space to append at least `additional` more bytes.
    ///
    /// Does nothing if enough space is already available. Otherwise, discards
    /// consumed bytes and may allocate or copy data. More space than requested
    /// may be reserved. Call [`compact`](Self::compact) first to reuse consumed
    /// space within the current capacity.
    ///
    /// # Panics
    ///
    /// Allocation and panic behavior follows
    /// [`BytesMut::reserve`](bytes::BytesMut::reserve).
    /// Consumed bytes may have been discarded before a panic.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        if additional <= self.spare() {
            return;
        }

        self.trim();
        self.inner.buf.reserve(additional);
        self.inner.buffer_size = self.inner.buffer_size.max(self.capacity());
    }

    /// Tries to make space for `additional` more bytes using existing storage.
    ///
    /// Returns `true` if at least `additional` bytes of append space are
    /// available, or `false` if the space could not be reclaimed. A split
    /// result that still shares the allocation can prevent reclamation.
    ///
    /// Does nothing if enough space is already available. Otherwise, discards
    /// consumed bytes even on failure, and may copy data. Call
    /// [`compact`](Self::compact) first to reuse consumed space within the
    /// current capacity.
    ///
    /// Does not allocate new byte storage, but is not allocation-free.
    #[inline]
    pub fn try_reclaim(&mut self, additional: usize) -> bool {
        if additional <= self.spare() {
            return true;
        }

        self.trim();
        let reclaimed = self.inner.buf.try_reclaim(additional);
        if reclaimed {
            // Reclamation can restore capacity outside the current view.
            self.inner.buffer_size = self.inner.buffer_size.max(self.capacity());
        }
        reclaimed
    }

    // Trim the consumed prefix and initialized spare tail from the data range.
    #[inline]
    fn trim(&mut self) {
        // Compaction is the caller's choice. Exclude the consumed prefix
        // before letting BytesMut reclaim storage or allocate.
        // advance can allocate a shared header when its inline offset
        // overflows, even though it does not allocate new byte storage.
        if self.inner.consumed != 0 {
            self.inner.buf.advance(self.inner.consumed);
            self.inner.filled -= self.inner.consumed;
            self.inner.consumed = 0;
        }

        // Exclude initialized spare bytes from the data BytesMut must retain.
        // Reclaimed storage can include bytes uninitialized by former owners,
        // so initialization tracking for the old tail cannot be kept.
        // SAFETY: removing the consumed prefix leaves 0..remaining initialized;
        // remaining <= buf.len(), so this only shortens the length. The counts
        // remain valid even if reservation subsequently panics or fails.
        unsafe { self.inner.buf.set_len(self.inner.remaining()) };
    }
}

#[cfg(test)]
mod test {
    use std::mem::MaybeUninit;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::BytesBuf;
    use crate::test::allocations;

    #[test]
    fn reservation_leaves_compaction_to_the_caller() {
        for compact in [false, true] {
            for reclaim in [false, true] {
                let mut storage = BytesBuf::with_capacity(16);
                storage.extend_from_slice(b"0123456789abcdef");
                let retained = storage.split_to(4);
                storage.consume(6);

                let (success, count) = allocations(|| {
                    let mut buffer = storage.as_buffer();
                    if compact {
                        buffer.compact();
                    }
                    if reclaim {
                        buffer.try_reclaim(4)
                    } else {
                        buffer.reserve(4);
                        true
                    }
                });

                // A retained split prevents BytesMut from recovering the
                // consumed prefix. Only explicit compaction reuses it here.
                assert_eq!(success, compact || !reclaim);
                assert_eq!(count, usize::from(!compact && !reclaim));
                assert_eq!(storage.buffer(), b"abcdef");
                assert_eq!(&retained[..], b"0123");
                assert_eq!(storage.consumed(), 0);
                if success {
                    assert!(storage.spare() >= 4);
                } else {
                    assert_eq!(storage.spare(), 0);
                }
            }
        }
    }

    #[test]
    fn reclaiming_released_storage_keeps_initialization_valid() {
        let mut storage = BytesBuf::with_capacity(16);
        storage.extend_from_slice(b"0123456789abcdef");
        let mut retained = storage.split_to(4);
        storage.consume(6);
        assert!(!storage.as_buffer().try_reclaim(4));
        retained.clear();
        retained.spare_capacity_mut().fill(MaybeUninit::uninit());
        drop(retained);

        let (success, count) = allocations(|| storage.as_buffer().try_reclaim(4));
        assert!(success);
        assert_eq!(count, 0);
        assert_eq!(storage.buf.as_ref(), b"abcdef");
        assert_eq!(storage.read_from(&mut &b"GH"[..]).unwrap(), 2);
        assert_eq!(storage.buffer(), b"abcdefGH");
    }

    #[test]
    fn sufficient_space_keeps_consumed_bytes_and_initialized_tail() {
        let mut storage = BytesBuf::with_capacity(16);
        storage.extend_from_slice(b"abcdef");
        storage.consume(2);
        storage.try_init(0xa5, storage.spare());
        let contents = storage.buf.to_vec();
        let address = storage.buffer().as_ptr();

        let (_, count) = allocations(|| {
            for additional in [0, 1, storage.spare()] {
                let mut buffer = storage.as_buffer();
                buffer.reserve(additional);
                assert!(buffer.try_reclaim(additional));
            }
        });
        assert_eq!(count, 0);
        assert_eq!(storage.consumed(), 2);
        assert_eq!(storage.buffer().as_ptr(), address);
        assert_eq!(storage.buf.as_ref(), contents);
        storage.unconsume(2);
        assert_eq!(storage.buffer(), b"abcdef");
    }

    #[test]
    fn reservation_failure_preserves_data_and_retained_splits() {
        for reclaim in [false, true] {
            let mut storage = BytesBuf::with_capacity(8);
            storage.extend_from_slice(b"abcdef");
            storage.try_init(0xa5, storage.spare());
            let retained = storage.split_to(1);
            storage.consume(1);

            if reclaim {
                assert!(!storage.as_buffer().try_reclaim(usize::MAX));
            } else {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        storage.as_buffer().reserve(usize::MAX);
                    }))
                    .is_err()
                );
            }
            assert_eq!(storage.consumed(), 0);
            assert_eq!(storage.buf.as_ref(), b"cdef");
            assert_eq!(storage.buffer(), b"cdef");
            assert_eq!(&retained[..], b"a");
            assert_eq!(storage.read_from(&mut &b"gh"[..]).unwrap(), 2);
            assert_eq!(storage.buffer(), b"cdefgh");
        }
    }
}
