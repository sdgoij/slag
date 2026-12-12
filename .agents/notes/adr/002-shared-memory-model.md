# ADR 002 — SharedArrayBuffer is an Rc block for one agent and SeqCst atomics for many

- Date: 2026-12-12
- Status: Accepted

## Context

ECMAScript chapter 28 (the memory model) only becomes observable once multiple
agents share a `SharedArrayBuffer`. The base engine runs one agent, so the model
is exercised only by the experimental `workers` feature, and the single-agent
build must stay unchanged — no atomics cost, no contention, no new thread
requirements — while the workers build satisfies the spec's synchronizes-with and
happens-before guarantees.

## Decision

`SharedBuffer` (`crates/crux/src/typed_array.rs`) has two representations chosen
by the `workers` feature:

- **Single agent (feature off):** `Rc<RefCell<Vec<u8>>>`. Access is borrow
  checked, there is no contention, and the `atomic_*` operations are plain
  read-modify-writes. Nothing is observable across threads because there is only
  one thread.
- **Workers (feature on):** `Arc<[AtomicU64]>` plus an `Arc<AtomicUsize>` length,
  8-byte aligned and `Send + Sync`. Byte access goes through the data pointer;
  Atomics operations use real `AtomicU8/16/32/64` accesses at naturally aligned
  offsets (the 8-aligned base makes Int32Array 4-aligned and BigInt64Array
  8-aligned). The block is cloned into every agent that views it.

All Atomics operations use `Ordering::SeqCst`, which supplies the total order
chapter 28.5/28.9 requires; there is no slag-level write buffer — every store is
immediately visible to the hardware model.

`Atomics.wait`/`notify` synchronize through a global registry keyed by
`(block_id, byte_offset)` — the block address, not the JS object, so different
`SharedArrayBuffer` objects over one block wake each other. The waiter registers
a `WaiterEvent` and blocks on its `Condvar`; the notifier sets `notified` and
`notify_one`s. Registration happens before each suspension, so a wake racing with
registration is harmless.

`[[CanBlock]]` is false on the main agent: `wait` throws `TypeError` there and
`waitAsync` is the only non-blocking path. A worker (`can_block = true`) runs the
chapter 28.11 loop.

Growth replaces the block and length in `BufferState`; views created before the
grow keep the old block and their captured length, so a grow never races with a
live view.

## Consequences

Positive:

- The single-agent build pays nothing for a feature it does not use, and its
  behavior is unchanged (the stated exit criterion).
- The workers build maps each language operation onto the chapter 28 event it
  names, with hardware atomics providing no-tear and SeqCst providing the order.
- The `(block_id, offset)` key makes wake-ups correct across distinct wrapper
  objects.

Negative:

- Two representations of one type must stay in step; a change to one is a change
  to both.
- The correctness argument rests on Rust's and the hardware's SeqCst semantics. A
  port to a weaker target must audit the `atomic_*` implementations.
- The main agent can never block, so a main-thread `wait` is an error rather than
  a suspension; programs must use `waitAsync` there.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Always `Arc<AtomicU64>` | Adds atomics cost and `Send` requirements to the single-agent engine for no observable benefit |
| A slag-level write buffer | The Rust/hardware model already provides the order; a buffer is another thing to get wrong |
| Key the wait registry by JS object | Two wrappers over one block would not wake each other |

## References

- `.notes/memory-model.md` — chapter 28 mapped onto the thread-per-agent design.
- `crates/crux/src/typed_array.rs` — `SharedBuffer` and the `atomic_*` ops.
- `crates/runtime/src/builtins/atomics.rs` — the waiter registry and the
  `wait`/`notify` loop.
- `crates/runtime` tests under `--features workers` — the message-pass and SeqCst
  counter stress cases.
