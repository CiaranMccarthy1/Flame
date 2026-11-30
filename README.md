# Flame

A sampling profiler that turns CPU stacks into an interactive HTML flame graph.

Build with `cargo build --release`. The binary is `target/release/flame`.

```sh
flame record -- ./my-program     # Profile a command
flame record -p 4242 -d 10        # Profile a running process for 10 seconds
flame render stacks.folded       # Generate a report from folded stacks
flame top stacks.folded          # Show the hottest functions in the terminal
```

`record` and `render` write `flame.html` by default. Click the report link printed by `record` to open it. Recording requires Linux x86_64. Attaching requires ptrace permission.

See `flame record --help` for recording options.

Sample reports (download and open in a browser) — [CPU-bound Rust](examples/busy-rust.html) and [two threads](examples/two-threads.html).

[MIT license](LICENSE)
