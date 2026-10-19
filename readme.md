# RCP Implementation

This RPC is bundled into a single Rust Cargo project and uses the following commands to test.

This is a horrible implementation but demonstrates RPC.

## Running

Start the server:

```bash
cargo run --release -- server 8080
```

In a second terminal, run the client:

```bash
cargo run --release -- client localhost 8080
```

### Batch of clients

To run a batch of clients at the same time (change the `10` if you don't want to use 10):

```bash
cargo build --release -q
for i in $(seq 10); do ./target/release/rcp_implementation client localhost 8080 > run_$i.txt 2>&1 & done; wait
for i in $(seq 10); do echo "--- run $i"; cat run_$i.txt; done > results.txt; rm run_*.txt
```

The results are saved to `results.txt`.

## Initial results

These were recorded with the client as a debug build, which is why its `local` times are slower than the server's.

From server:

```
listening on port 8080 with 7 worker threads
hash_compute: 1.79 µs
sorted_array: 13.93 µs
matrix_multiply: 0.60 µs
```

From client:

```
hash_compute     ok        rpc     357.78 µs   local       1.46 µs
sorted_array     ok        rpc     495.27 µs   local      13.71 µs
matrix_multiply  ok        rpc     336.39 µs   local       0.55 µs
```

Its clear there is space for optimization