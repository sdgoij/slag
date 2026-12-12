# ADR 013 — An agent is confined to one thread; the process-global interner and the per-call global reload are recorded defects, not accepted design

- Date: 2026-12-12
- Status: Accepted (thread-per-agent landed; a per-agent interner and the residual all-names reload are open)

## Context

The base engine runs one agent; ES2026's memory model becomes observable only
when workers share a `SharedArrayBuffer`, which the opt-in `workers` feature
implements as one `Agent` per OS thread (`crates/runtime/src/workers.rs:1-7`;
`../../../.notes/memory-model.md`). Confinement is compiler-enforced: `Agent`
(`crates/runtime/src/agent.rs:2043`) owns `Rc<AgentRoots>`, so it is
`!Send`/`!Sync`, and `Gc` is `!Send`/`!Sync` — "a heap is agent-local"
(`crates/crux/src/heap.rs:486-488`); the heap is thread-local (`:1382`).
Audit #10 records the process-global interner and #9 the per-call global scan
(`../../../.notes/design-audit.md` #9-#10).

## Decision

**Landed: an agent is confined to one thread, and its heap and values are
thread-local. The process-global interner is a recorded defect with a
proposed fix, not an accepted design.**

- **Thread affinity.** No `Agent`, `Value` or `Gc<T>` crosses a thread:
  `Agent` is `!Send`/`!Sync` through `Rc<AgentRoots>` (`agent.rs:2045`), `Gc`
  is `!Send`/`!Sync` (`heap.rs:486-488`), and "A `Value` itself cannot cross
  the thread boundary: it is `Rc`-based" (`workers.rs:21`). "Single-threaded
  per agent" means safe Rust forbids two threads touching one agent, not one
  thread per process.
- **Worker mechanism.** A worker is a fresh `Agent` built inside
  `std::thread::spawn` (`workers.rs:22-38`), behind the opt-in `workers`
  feature (`crates/runtime/Cargo.toml:80`; `crates/runtime/src/lib.rs:50`).
  Signifiers are process-unique (`NEXT_AGENT_ID`, `agent.rs:25`, consumed at
  `:3103`).
- **The heap is thread-granular.** The thread-local heap may be shared by
  several live agents on one thread (`agent.rs:305-320`; `heap.rs:1382`); the
  thread, not the agent, owns the arena.
- **Atoms are process-global and append-only.** `AtomId` is a `u32`
  (`crates/crux/src/string.rs:673`), `Interner` only appends (`:676-698`), and
  `PropertyKey::String(AtomId)` keys properties by it (`property.rs:16`).

**Open (recorded, not fixed):**

- **The interner is still one process-global mutex.**
  `static INTERNER: OnceLock<Mutex<Interner>>` (`string.rs:700`);
  `with_interner` locks it (`:702-708`) and `intern` (`:812-826`)/`lookup`
  (`:924-934`) fall through on a memo miss, which `INTERN_MEMO`/`LOOKUP_MEMO`
  (`:784-789`) only mask. Audit #10's fix — "a per-agent (or thread-local)
  interner" — has **not** landed; it must also move the `OnceLock<AtomId>`
  specials (`:890-921`) to the same granularity. Because a thread's heap may
  serve several agents, a per-agent interner assumes they never share an
  object; a thread-local one is the lower-risk fix.
- **The global reload is still O(#declared slots) per uncertified call.** A
  sync point emits `ScriptGlobalFlush`/`ScriptGlobalReload`
  (`ir.rs:24908-24949`), and the comment says it "reloads every declared one
  after it" (`ir.rs:23198-23211`; handlers `cold.rs:2761`/`:2789`). Audit #9
  is **partly** answered — `script_sync_point` skips a global-blind callee
  (`ir.rs:24892-24906`; skill §10) and a loop's flush is narrowed
  (`begin_loop_sync`, `:24974`) — but `emit_script_global_reload` still uses
  every declared slot (`script_slot_pairs`, `:24954-24965`), so the
  may-observe summary does not narrow the reload set.

## Consequences

Positive:

- No value crosses a thread, so the collector needs no cross-thread barrier,
  and the single-agent build pays no atomics for `SharedArrayBuffer` (ADR 002).
- One atom id keeps `PropertyKey` equality O(1) and every `AtomId`-keyed cache
  in agreement; the memo makes a repeated name 5.3 ns versus 55 ns per new
  literal (`string.rs:726-729`), and `workers` is a feature no single-agent
  host links.

Negative:

- On the workers build every cold intern contends on one `Mutex`; a
  parser-heavy worker still serializes with its peers.
- A per-thread interner makes atom ids incomparable across threads; keys
  crossing agents must go through text (the audit's "facade can key by text
  at the boundary").
- The interner is append-only (`string.rs:715`), so dynamic names grow it
  without bound; the memos are capped (`MEMO_SLOTS = 256`), the interner is not.
- A certified script with G declared globals still pays O(G) global reads per
  uncertified call.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Keep the global interner as-is | Rejected by the audit: a process-wide lock is the wrong shape for one agent per thread |
| A per-agent `Interner` | The recorded fix, not landed; needs `intern`/`lookup` to reach the agent and the `OnceLock<AtomId>` specials made per-agent |
| A thread-local `Interner` | Matches the thread-local heap; also not landed |
| Serialize all agents on one thread | Forgoes chapter 28 and the landed workers design |
| Certify every callee to remove the reload | `certified_functions` declines any body that can observe globals (skill §10) |

## References

- `../../../.notes/design-audit.md` — #9, #10.
- `../../../.notes/memory-model.md` — §1-§2, §7.
- `../../../.agents/skills/slag-bytecode-vm/SKILL.md` — §10.
- `crates/crux/src/string.rs` — `Interner`, `INTERNER`, `intern`, `lookup`,
  the memos and atom specials.
- `crates/crux/src/heap.rs` — thread-local `CURRENT`, `Gc`'s `!Send`/`!Sync`;
  `crates/crux/src/property.rs` — `PropertyKey::String(AtomId)`.
- `crates/runtime/src/agent.rs` — `Agent`, `AgentRoots`, `NEXT_AGENT_ID`.
- `crates/runtime/src/workers.rs` — `spawn_worker`.
- `crates/runtime/src/ir.rs` — `script_sync_point`, `emit_script_global_flush`,
  `emit_script_global_reload`, `begin_loop_sync`; `crates/runtime/src/ir/cold.rs`
  — the handlers.
- ADR 002 — `SharedArrayBuffer` is `Rc` for one agent, SeqCst atomics for many.
