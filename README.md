# Flame

Flame samples native stacks and produces a self-contained, interactive HTML flame graph.

Build with `cargo build --release`. The binary is `target/release/flame`. Recording requires Linux x86_64. Flame can profile a command it launches without root. Attaching to an existing process depends on Linux ptrace permissions.

```sh
flame record -- ./my-program
flame record --mode off-cpu -- ./my-program
flame record --mode wall -p 4242 -d 10
flame render stacks.folded
flame top stacks.folded
```

`record` prints the report’s output path. Both `record` and `render` default to `flame.html`.

## Recording modes

- `on-cpu` (default) samples runnable threads. Use it to find where a program spends CPU time.
- `off-cpu` samples threads in interruptible or uninterruptible sleep (`S` or `D`). Use it to find time spent waiting on locks, timers, or I/O.
- `wall` shows both in one graph. On-CPU stacks are warm and off-CPU stacks are cool. Use the wait-category checkboxes to hide individual categories. The legacy `--all-states` flag still selects this mode.

A recording sample represents `1 / Hz` seconds of thread-time. With several threads, summed thread-time can exceed elapsed time. The terminal summary shows the five largest off-CPU categories as a share of sampled thread-time. `--folded` keeps integer sample counts and stores the wait category as the last frame for compatibility with folded-stack tools.

## Wait categories

Flame uses the kernel’s syscall name, such as `futex`, `read`, or `epoll_wait`. Unknown syscall numbers appear as `syscall_<n>`. If no syscall number is available, Flame falls back to the kernel wait channel when readable, or `blocked` otherwise. Uninterruptible sleeps are grouped as `disk (D)`, which can include waits unrelated to disk.

Use `--exclude-wait futex,read` to remove categories. Use `--min-wait-ms 20` to count only ticks after the same syscall and instruction pointer have been observed for at least 20 ms. A wait that ends and starts at the same point between ticks can appear continuous.

## Overhead and limitations

Interrupting a blocked thread can change its syscall result. In a local check, the old sampler made a one-second `epoll_wait` return an error after 2 ms. Off-CPU sampling reads the program counter and stack pointer from procfs and copies the stack through `/proc/<pid>/mem` while the thread stays blocked. It reuses the captured stack across unchanged ticks.

At 99 Hz on the two-thread lock fixture, five off-CPU runs reported **0 µs sampled-thread pause**. Median fixture elapsed time was 1,000 ms in both cases. Combined profiler and fixture CPU time was 13.5 ms, compared with 1.2 ms for the fixture alone.

Flame cannot separate runqueue delay from execution. On-CPU sampling uses ptrace, and a runnable thread can enter a wait between the state read and the interrupt. Blocked-stack snapshots can also race with a wakeup. Procfs does not supply `rbp`, so a blocked stack can end at frame-pointer-based unwind rules. Restricted procfs access can leave a category without a stack. Stripped libraries may appear as `[libname]`.

## Examples

Download and open a report in a browser. [CPU-bound Rust](examples/busy-rust.html) · [Two CPU-bound threads](examples/two-threads.html) · [Off-CPU mutex contention](examples/off-cpu-lock.html)

[MIT license](LICENSE)
