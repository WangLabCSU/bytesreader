# Benchmarks

## reading

Compare complete record reads with `BytesReader`, `LeftoverReader<BufReader<_>>`,
`std::io::BufReader`, and `BytesMut`. Results are grouped by item type and show
median, minimum, and maximum times, along with throughput.

The `leftover` comparisons use `fill_view` with `take_view` for borrowed
records and `take_owned` for a new `Vec<u8>` per record. Both accumulate
records that span reads. A separate `leftover::read_until` comparison uses
a fresh `Vec` per record, matching the standard `read_until` comparison.
All methods use the same input and initial buffer capacity, and verify
every record byte before timing. Default comparisons use 16 timed rounds;
`--aligned-records` includes six additional controls and uses 22 rounds.

```sh
cargo bench --bench reading
```

Pass options after `--`, for example: `cargo bench --bench reading -- --summary=no`.

| Argument             | Effect                                   |
| -------------------- | ---------------------------------------- |
| `--summary=yes`      | Compare mixed sizes (default).           |
| `--summary=no`       | Compare each payload size separately.    |
| `--show-round-times` | Also print the time for each round.      |
| `--aligned-records`  | Compare records that fit in one read.    |
| `--test`             | Verify output without timing.            |

`--show-round-times` requires `--summary=no` or `--aligned-records`.
Individual payloads range from 0 to 1500 B in 20 B steps, then 4, 8, 16, 32,
64 and 100 KiB. Each record also includes a newline byte.

`--aligned-records` adds a table comparing `take_view` with `fill_buf`,
slicing, and `consume` when each record arrives in one read. It includes
borrowed and copied results. A short read can split a record and cause these
tests to fail.

## methods

Compare `read_exact`, `read_vectored`, `read_to_end` and `read_to_string` on
`BytesReader` and `std::io::BufReader`. The benchmark also includes a
`BytesReader` wrapper that uses the default `Read` methods. Results are in
milliseconds per file and MiB/s.

```sh
cargo bench --bench methods
```

Both benchmarks support the `nightly` feature. For example:
`cargo +nightly bench --bench reading --features nightly`.

## Profiling

Enable the `hotpath` feature to measure functions in the library and the
`profile` example:

```sh
cargo run --profile profiling --example profile --features hotpath -- owned 180 8192 3
```

The arguments select the record mode (`bytes`, `view`, or `owned`), payload
size, initial buffer capacity, and number of passes. Use
`--features hotpath-alloc` to include allocation tracking. Profiling adds
measurement overhead, so use the benchmarks above for performance comparisons.

The buffer must hold at least two complete records, including their newline
bytes, and the number of passes must be positive.

Both profiling features are disabled by default. Without either feature,
the example runs without instrumentation and `hotpath` is not compiled.
