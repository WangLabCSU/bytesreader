# bytesreader

[<img alt="github" src="https://img.shields.io/badge/github-WangLabCSU/bytesreader-8da0cb?style=for-the-badge&labelColor=555555&logo=github" height="20">](https://github.com/WangLabCSU/bytesreader)
[<img alt="crates.io" src="https://img.shields.io/crates/v/bytesreader.svg?style=for-the-badge&color=fc8d62&logo=rust" height="20">](https://crates.io/crates/bytesreader)
[<img alt="docs.rs" src="https://img.shields.io/badge/docs.rs-bytesreader-66c2a5?style=for-the-badge&labelColor=555555&logo=docs.rs" height="20">](https://docs.rs/bytesreader)
[<img alt="build status" src="https://img.shields.io/github/actions/workflow/status/WangLabCSU/bytesreader/ci.yml?branch=main&style=for-the-badge" height="20">](https://github.com/WangLabCSU/bytesreader/actions?query=branch%3Amain)

**bytesreader** is a growable buffered reader for records, including those
larger than its input buffer. Keep data in the buffer while reading more,
then borrow a slice or take ownership of it as a `BytesMut`.

Like [`std::io::BufReader`](https://doc.rust-lang.org/std/io/struct.BufReader.html),
`BytesReader` implements `Read` and `BufRead`, and supports seeking when the
source does.

The default build supports Rust 1.85 and later. The optional profiling features
(`hotpath` and `hotpath-alloc`) require Rust 1.88 or later. On nightly Rust,
the `nightly` feature uses `Read::read_buf` to fill the buffer.

## Reading example

The `LineReader` below calls `read_more` until it finds a newline or reaches
EOF. Given `b"abc\ntail"`, `take_view(..3, Some(4))` borrows `b"abc"` and
consumes the newline, leaving `b"tail"` for the next call. Passing `None`
would consume only the three selected bytes.

`read_view` borrows the line, and `read_owned` copies it into a `Vec<u8>`.
To keep the line without copying it, `read_bytes` passes the same range and
consume count to `take_bytes` and returns an owned `BytesMut`. All three
methods also return a final line that ends at EOF without a newline.

```rust
use std::io::{self, Read};

use bytes::BytesMut;
use bytesreader::BytesReader;
use bytesreader::policy::DefaultPolicy;

struct LineReader<R> {
    reader: BytesReader<R, DefaultPolicy>,
}

impl<R: Read> LineReader<R> {
    fn with_capacity(capacity: usize, source: R) -> Self {
        Self {
            reader: BytesReader::with_capacity(capacity, source),
        }
    }

    fn read_bytes(&mut self) -> io::Result<Option<BytesMut>> {
        let Some((end, consume)) = self.line_bounds()? else {
            return Ok(None);
        };
        Ok(Some(self.reader.take_bytes(..end, Some(consume))))
    }

    fn read_view(&mut self) -> io::Result<Option<&[u8]>> {
        let Some((end, consume)) = self.line_bounds()? else {
            return Ok(None);
        };
        Ok(Some(self.reader.take_view(..end, Some(consume))))
    }

    fn read_owned(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.read_view()?.map(|record| record.to_vec()))
    }

    fn line_bounds(&mut self) -> io::Result<Option<(usize, usize)>> {
        let mut scanned = 0;
        loop {
            if let Some(offset) = self.reader.buffer()[scanned..]
                .iter()
                .position(|&b| b == b'\n')
            {
                let end = scanned + offset;
                return Ok(Some((end, end + 1)));
            }
            scanned = self.reader.buffer().len();
            match self.reader.read_more() {
                Ok(0) => return Ok(self.reader.has_remaining().then_some((scanned, scanned))),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

fn main() -> io::Result<()> {
    let mut reader = LineReader::with_capacity(4, &b"alpha\nbeta\ngamma"[..]);
    let bytes = reader.read_bytes()?.unwrap();
    assert_eq!(reader.read_view()?, Some(&b"beta"[..]));
    let owned = reader.read_owned()?.unwrap();
    assert_eq!(reader.read_view()?, None);
    drop(reader);
    assert_eq!(&bytes[..], b"alpha");
    assert_eq!(owned, b"gamma");
    Ok(())
}
```

## Buffer management policies

`new`, `with_capacity`, and `try_new_with` use `DefaultPolicy`, which reuses
consumed space and grows the buffer as needed, even from zero capacity.
To choose another policy, use `with_policy(policy, inner)` or
`with_policy_and_capacity(policy, capacity, inner)`.

For example, `MinSpare::new(4096)` leaves room for at least 4096 bytes
before each read into the buffer. Passing zero to `MinSpare::new` requests
one byte of space.

```rust
use std::io::{self, BufRead};

use bytesreader::BytesReader;
use bytesreader::policy::MinSpare;

fn main() -> io::Result<()> {
    let mut reader = BytesReader::with_policy_and_capacity(MinSpare::new(4096), 0, &b"hello"[..]);
    assert_eq!(reader.fill_buf()?, b"hello");
    assert!(reader.capacity() >= 4096);
    Ok(())
}
```

The reader calls the policy before reading into its buffer. `fill_buf` does
this only when the buffer is empty. `read_more` can append input while data
remains. Reads that bypass the buffer also bypass the policy.

For a custom policy, implement `bytesreader::policy::BufferPolicy`. Its
`make_room` method receives a `Buffer`. Use `compact` to reuse consumed
space, `try_reclaim` to recover existing storage, or `reserve` to allow
growth. Making room may allocate or copy data.

On success, leave at least one byte of append space. The reader panics if
the policy returns `Ok(())` with no space available. If the policy returns
an error, the reader propagates it before reading from the source. Changes
the policy has already made still take effect.

## Performance

`BytesReader` is useful for complex parsers that need to see a record as
one slice even when it spans several reads. As input arrives, `read_more`
appends it to the partial record. Once you find its end, you can borrow it
with `take_view` or keep it with `take_bytes(..end, None)`. Taking ownership
this way saves a full copy for a large record. For a small record, splitting
off a `BytesMut` can itself allocate, and copying the bytes into a `Vec<u8>`
with `take_view(..end, None).to_vec()` can be cheaper.

For short, delimiter-separated records, you can often scan each chunk on
its own. If you already have a `BufRead`, [`leftover`](https://github.com/WangLabCSU/leftover)
can join the pieces when a record crosses a buffer boundary. In the 20–500 B
mix below, borrowing lines through `LeftoverReader` took about as long as
borrowing them directly from `BufReader`. Both were slightly faster than
`BytesReader` on that input.

### Reading variable-length lines

The [reading benchmark](https://github.com/WangLabCSU/bytesreader/blob/main/benches/README.md#reading)
compares borrowing a line, copying it into a `Vec<u8>`, and returning an
owned `BytesMut`. The timings below include reading from a cached file,
finding the newline, and returning the line with its newline. Each owned
result is dropped before the next read.

All readers start with an 8 KiB buffer. Each input cycles through the record
lengths in one column, including the newline. The first three mixes use 20 B
steps. The oversized mix cycles through records just over 16 KiB, 64 KiB,
100 KiB, 256 KiB, and 1 MiB. Cells show time per record as the range of
median times across three runs.

Measurements ran on an Intel Core i7-13700KF under WSL2 with
Rust 1.101.0-nightly (`7189d39d9`) and the `nightly` feature. Each run used
one CPU, with two warm-ups followed by 16 timed rounds of four passes each.
Method order rotated each round. Both timings and the relative performance
of the readers can vary across machines.

| Result     | Reader and operation                 | 20–500 B (ns) | 520–1,000 B (ns) | 1,020–1,500 B (ns) | Oversized (µs) |
| ---------- | ------------------------------------ | ------------: | ---------------: | -----------------: | -------------: |
| `&[u8]`    | `BytesReader::take_view`             |   22.84–23.34 |      58.07–59.10 |        94.84–96.34 |    27.60–33.55 |
| `&[u8]`    | `BufReader` slice                    |   22.21–22.52 |      54.36–55.71 |        86.95–90.15 |    28.95–35.19 |
| `&[u8]`    | `LeftoverReader` + `view.take_view`  |   22.37–22.68 |      55.28–55.53 |        87.14–90.91 |    30.15–35.52 |
| `BytesMut` | `BytesReader::take_bytes`            |   34.35–35.41 |      68.47–69.23 |      103.40–106.77 |    28.23–34.71 |
| `BytesMut` | `BufReader` + `BytesMut::from`       |   31.35–31.60 |      68.07–69.39 |      113.09–118.37 |    37.86–46.51 |
| `Vec<u8>`  | `BytesReader::take_view` + `to_vec`  |   29.81–30.19 |      67.91–68.86 |      121.25–123.37 |    38.96–45.38 |
| `Vec<u8>`  | `BufReader` + `to_vec`               |   29.37–29.69 |      64.89–67.97 |      112.32–113.49 |    37.54–43.80 |
| `Vec<u8>`  | `BufReader` + `mem::take`            |   32.13–32.86 |      72.82–76.74 |      125.10–127.96 |    31.84–39.26 |
| `Vec<u8>`  | `LeftoverReader` + `view.take_owned` |   29.99–31.46 |      67.01–68.61 |      112.81–117.40 |    37.23–45.90 |
| `Vec<u8>`  | `BufReader` + `read_until`           |   45.23–45.68 |    106.29–108.29 |      174.49–179.75 |    41.28–45.17 |
| `Vec<u8>`  | `leftover::read_until`               |   35.03–36.17 |      76.92–79.37 |      128.95–130.74 |    31.65–38.02 |

The `LeftoverReader` rows wrap a `BufReader`. Both `read_until` calls also
use a `BufReader` and write each line into a fresh `Vec<u8>`. The
`BufReader` rows labeled `to_vec` and `mem::take` differ only when a line
spans reads. Both collect its pieces in a temporary `Vec`. The former
copies the completed line to reuse that storage, and the latter hands the
`Vec` to the caller.

The same benchmark also reads files in which every line has the same
payload length. Its [per-size table](https://github.com/WangLabCSU/bytesreader/blob/main/benches/README.md#fixed-payload-sizes)
lets you compare these operations at each of the 82 measured sizes.
