//! Policies for managing buffer space.
//!
//! Use [`DefaultPolicy`] for automatic buffer growth, [`MinSpare`] to request
//! a minimum amount of append space, or implement [`BufferPolicy`] for a custom
//! strategy.

use std::io;

pub use crate::buffer::Buffer;

/// Controls how a buffer makes space for additional data.
///
/// Implement [`make_room`](Self::make_room) to choose when to reuse consumed
/// space and when to reserve more storage. Policies can keep state between calls.
///
/// # Examples
///
/// This policy reuses consumed space and returns an error if the buffer is full:
///
/// ```
/// use std::io;
///
/// use bytesreader::policy::{Buffer, BufferPolicy};
///
/// struct ReuseOnly;
///
/// impl BufferPolicy for ReuseOnly {
///     fn make_room(&mut self, buffer: &mut Buffer<'_>) -> io::Result<()> {
///         buffer.compact();
///         if buffer.spare() == 0 {
///             return Err(io::Error::other("buffer is full"));
///         }
///         Ok(())
///     }
/// }
/// ```
pub trait BufferPolicy {
    /// Makes space to append more data.
    ///
    /// On success, at least one byte of append space must be available through
    /// [`Buffer::spare`]. Making room may discard consumed bytes, allocate,
    /// or copy data.
    ///
    /// This trait is safe to implement, so callers must check the available
    /// space rather than rely on an implementation to uphold this requirement.
    /// In particular, unsafe code must not assume that append space is nonempty.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy cannot make space. Changes to the buffer
    /// and policy are not rolled back on error.
    fn make_room(&mut self, buffer: &mut Buffer<'_>) -> io::Result<()>;
}

/// A policy that reuses consumed space and grows the buffer as needed.
///
/// Making room may allocate or copy buffered data. The buffer can grow from
/// zero capacity; no fixed size limit is imposed by this policy.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPolicy;

impl DefaultPolicy {
    /// Creates the default buffer management policy.
    #[inline]
    pub const fn new() -> Self {
        Self
    }
}

impl BufferPolicy for DefaultPolicy {
    /// Makes space to append more data, reusing or growing the buffer as needed.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::OutOfMemory`] if the remaining data already
    /// occupies the maximum supported capacity.
    // Keep space decisions visible to the concrete read operation.
    #[inline(always)]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "DefaultPolicy"))]
    fn make_room(&mut self, buffer: &mut Buffer<'_>) -> io::Result<()> {
        // Keep the space target across splits, which can shrink the current view.
        let min_spare = (buffer.buffer_size() / 2).max(1);
        if min_spare <= buffer.spare() {
            return Ok(());
        }

        // Compact only when it supplies the next batch and copies no more
        // bytes than have been consumed.
        // spare + consumed == capacity - remaining, so the sum cannot overflow.
        if min_spare <= buffer.spare() + buffer.consumed()
            && buffer.consumed() >= buffer.remaining()
        {
            buffer.compact();
            return Ok(());
        }

        // Double the recorded capacity when the remaining data exceeds the
        // space target. Otherwise, request the usual amount for reuse.
        let remaining = buffer.remaining();
        let additional = if remaining > min_spare {
            let cap = buffer
                .buffer_size()
                .saturating_mul(2)
                .min(isize::MAX as usize);
            // buffer_size >= current capacity >= remaining, and remaining
            // fits in isize::MAX, so this subtraction cannot underflow.
            cap - remaining
        } else {
            // Rounding the half-size request down keeps it and remaining
            // within the capacity limit.
            min_spare
        };

        // The capped growth target can leave no append space at the limit.
        if additional == 0 {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        buffer.reserve(additional);
        Ok(())
    }
}

/// A policy that keeps a minimum amount of space available for appending data.
///
/// Each successful call to [`make_room`](BufferPolicy::make_room) leaves room
/// for at least the number of bytes requested in [`new`](Self::new). This is
/// a minimum amount of free space, not a limit on the buffer size.
/// Making room may allocate, copy data, or discard consumed bytes.
#[derive(Clone, Copy, Debug)]
pub struct MinSpare(usize);

impl MinSpare {
    /// Creates a policy that requests at least `additional` bytes of append
    /// space on each call to [`make_room`](BufferPolicy::make_room).
    ///
    /// An `additional` value of zero requests one byte.
    #[inline]
    pub const fn new(additional: usize) -> Self {
        if additional == 0 {
            Self(1)
        } else {
            Self(additional)
        }
    }
}

impl BufferPolicy for MinSpare {
    /// Makes at least the configured amount of append space available.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::OutOfMemory`] if the remaining data and requested
    /// append space would exceed `isize::MAX` bytes.
    #[inline]
    fn make_room(&mut self, buffer: &mut Buffer<'_>) -> io::Result<()> {
        if self.0 <= buffer.spare() {
            return Ok(());
        }
        if self.0 > (isize::MAX as usize - buffer.remaining()) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        buffer.reserve(self.0);
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::io;

    use super::{BufferPolicy, DefaultPolicy, MinSpare};
    use crate::buffer::BytesBuf;
    use crate::test::allocations;

    #[test]
    fn policies_make_space_for_empty_full_and_split_buffers() {
        let mut default = DefaultPolicy::new();
        let mut zero = MinSpare::new(0);
        let mut one = MinSpare::new(1);
        let mut eight = MinSpare::new(8);
        for (policy, minimum) in [
            (&mut default as &mut dyn BufferPolicy, 1),
            (&mut zero, 1),
            (&mut one, 1),
            (&mut eight, 8),
        ] {
            for capacity in [0, 1, 2, 3, 8] {
                let mut buffer = BytesBuf::with_capacity(capacity);
                policy.make_room(&mut buffer.as_buffer()).unwrap();
                assert!(buffer.spare() >= minimum);

                let data = vec![b'x'; buffer.capacity()];
                buffer.extend_from_slice(&data);
                policy.make_room(&mut buffer.as_buffer()).unwrap();
                assert!(buffer.spare() >= minimum);
                assert_eq!(buffer.buffer(), data);

                buffer.extend_from_slice(&vec![b'y'; buffer.spare()]);
                let expected = buffer.buffer().to_vec();
                let retained = buffer.split_to(buffer.remaining());
                assert_eq!(buffer.capacity(), 0);
                policy.make_room(&mut buffer.as_buffer()).unwrap();
                assert!(buffer.spare() >= minimum);
                assert!(buffer.is_empty());
                assert_eq!(&retained[..], expected);
            }
        }
    }

    #[test]
    fn default_policy_uses_the_last_half_of_odd_capacity() {
        for capacity in [3, 5, 7] {
            let mut buffer = BytesBuf::with_capacity(capacity);
            let data = &b"abcd"[..capacity / 2 + 1];
            buffer.extend_from_slice(data);
            let (_, count) = allocations(|| {
                DefaultPolicy::new()
                    .make_room(&mut buffer.as_buffer())
                    .unwrap();
            });
            assert_eq!(count, 0);
            assert_eq!(buffer.capacity(), capacity);
            assert_eq!(buffer.spare(), capacity / 2);
            assert_eq!(buffer.buffer(), data);
        }
    }

    #[test]
    fn default_policy_reserves_recorded_space_after_splitting() {
        let data: Vec<_> = (0..64).collect();
        for (filled, split, consumed) in [
            (64, 32, 0),
            (63, 32, 0),
            (64, 56, 0),
            (63, 24, 24),
            (64, 24, 24),
            (63, 32, 16),
            (64, 32, 16),
            (64, 32, 24),
            (64, 40, 16),
        ] {
            let mut buffer = BytesBuf::with_capacity(64);
            buffer.extend_from_slice(&data[..filled]);
            let retained = buffer.split_to(split);
            buffer.consume(consumed);
            let (_, count) = allocations(|| {
                for _ in 0..2 {
                    DefaultPolicy::new()
                        .make_room(&mut buffer.as_buffer())
                        .unwrap();
                }
            });
            assert_eq!(count, 1);
            assert!(buffer.spare() >= 32);
            assert_eq!(buffer.as_buffer().buffer_size(), 64);
            assert_eq!(buffer.buffer(), &data[split + consumed..filled]);
            assert_eq!(&retained[..], &data[..split]);
        }
    }

    #[test]
    fn default_policy_retains_the_growth_target_when_splitting_exhausts_capacity() {
        for requested in [8, 128] {
            for tail in [0, 1] {
                let mut buffer = BytesBuf::new();
                buffer.reserve(requested);
                let capacity = buffer.capacity();
                let data = vec![b'x'; capacity - tail];
                buffer.extend_from_slice(&data);
                let retained = buffer.split_to(buffer.remaining());
                assert_eq!(buffer.capacity(), tail);
                DefaultPolicy::new()
                    .make_room(&mut buffer.as_buffer())
                    .unwrap();
                assert!(buffer.spare() >= capacity / 2);
                assert_eq!(buffer.as_buffer().buffer_size(), capacity);
                assert_eq!(&retained[..], data);
            }
        }
    }

    #[test]
    fn min_spare_rejects_capacity_overflow_without_changing_data() {
        for additional in [isize::MAX as usize, isize::MAX as usize + 1, usize::MAX] {
            let mut buffer = BytesBuf::with_capacity(8);
            buffer.extend_from_slice(b"abcdef");
            let retained = buffer.split_to(1);
            buffer.consume(1);
            let result = MinSpare::new(additional).make_room(&mut buffer.as_buffer());
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            assert_eq!(buffer.consumed(), 1);
            assert_eq!(buffer.buffer(), b"cdef");
            assert_eq!(&retained[..], b"a");
            MinSpare::new(8).make_room(&mut buffer.as_buffer()).unwrap();
            assert!(buffer.spare() >= 8);
            assert_eq!(buffer.buffer(), b"cdef");
        }
    }

    #[test]
    fn default_policy_recovers_released_split_space() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let address = buffer.buffer().as_ptr();
        drop(buffer.split_off(8));
        assert_eq!(buffer.capacity(), 8);
        DefaultPolicy::new()
            .make_room(&mut buffer.as_buffer())
            .unwrap();
        assert_eq!(buffer.buffer().as_ptr(), address);
        assert_eq!(buffer.buffer(), &[b'x'; 8]);
        assert!(buffer.spare() >= 8);
    }

    #[test]
    fn default_policy_grows_when_a_released_suffix_cannot_supply_a_read_batch() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let retained = buffer.split_to(48);
        buffer.reserve(24);
        buffer.extend_from_slice(&[b'y'; 8]);
        assert_eq!(buffer.capacity(), 40);
        assert_eq!(buffer.as_buffer().buffer_size(), 64);

        drop(buffer.split_off(24));
        let (_, count) = allocations(|| {
            DefaultPolicy::new()
                .make_room(&mut buffer.as_buffer())
                .unwrap();
            DefaultPolicy::new()
                .make_room(&mut buffer.as_buffer())
                .unwrap();
        });
        assert_eq!(count, 1);
        assert!(buffer.capacity() >= 56);
        assert_eq!(buffer.as_buffer().buffer_size(), buffer.capacity());
        assert!(buffer.spare() >= 32);
        assert_eq!(&buffer.buffer()[..16], &[b'x'; 16]);
        assert_eq!(&buffer.buffer()[16..], &[b'y'; 8]);
        assert_eq!(&retained[..], &[b'x'; 48]);
    }

    #[test]
    fn default_policy_compacts_consumed_space_or_grows_above_half_full() {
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
            let address = buffer.buffer().as_ptr();
            buffer.consume(consumed);
            DefaultPolicy::new()
                .make_room(&mut buffer.as_buffer())
                .unwrap();
            if !grows {
                assert_eq!(buffer.capacity(), 64);
                assert_eq!(buffer.buffer().as_ptr(), address);
            } else {
                assert!(buffer.capacity() >= 128);
            }
            assert_eq!(buffer.as_buffer().buffer_size(), buffer.capacity());
            assert_eq!(buffer.buffer(), vec![0x5a; filled - consumed]);
            assert!(buffer.spare() >= 32);
        }
    }

    #[test]
    fn default_policy_reuses_capacity_across_refills() {
        let mut buffer = BytesBuf::with_capacity(64);
        buffer.extend_from_slice(&[b'x'; 64]);
        let address = buffer.buffer().as_ptr();
        for _ in 0..3 {
            buffer.consume(36);
            DefaultPolicy::new()
                .make_room(&mut buffer.as_buffer())
                .unwrap();
            assert_eq!(buffer.capacity(), 64);
            assert_eq!(buffer.buffer().as_ptr(), address);
            assert_eq!(buffer.buffer(), &[b'x'; 28]);
            assert!(buffer.spare() >= 32);
            buffer.extend_from_slice(&[b'x'; 36]);
        }
    }
}
