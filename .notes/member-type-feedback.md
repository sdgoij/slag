# Member-read value-type feedback (C0 probe): measurement and verdict

The C0 slice of plan §4.3: record, per member-read *site*, whether the read's
result is consistently a `Number`, so a later slice could type the read
`Type::Number` and unbox the arithmetic that consumes it. This round built only
the **recorder** and measured its coverage and cost. Nothing consumes it; no
lowering changed. Seam: `SLAG_MEMBER_TYPE_FEEDBACK` (default off).

## What was built

- `feedback::MemberReadSite` gained `type_samples` / `type_non_number` /
  `type_counted` / `type_hits` and `observe_value(is_number)`. A site is
  **consistently Number** after `MEMBER_TYPE_SAMPLES` (6) Number reads; the first
  non-Number **latches** it off forever (`type_non_number`) so a later deopt can
  never re-type the site and loop the optimizer. This latch is the soundness
  premise of any later typed read; it is locked down by a unit test now even
  though nothing consumes it.
- `ir::CompiledBody::record_member_read_type(ip, is_number)` — its own seam gate
  and its own lazily allocated store, called from the interpreter's
  `Step::GetMemberName` arm. Recording touches only the per-body `Feedback`
  record; it does **not** touch the `MAX_CACHE_ENTRIES` map/value-cell caches, so
  it introduces no cache-eviction defect (contrast `slag-scaling-defects`).
- Global coverage counters (`mtype` dump at exit): every recorded read, reads
  served by a counted Number site, and the counts of Number / non-Number sites.

## Coverage (the deliverable)

`covered_pct` = reads served by a *consistently Number* site / all recorded
reads. On the **default JIT build** the recorded-read denominator is only the
*interpreted* subset; the compiled hot reads emit no `Step::GetMemberName` and
are invisible.

| row | JIT build: reads / covered / % / #num sites | fully interpreted ceiling (`--jitless`): reads / covered / % |
|---|---|---|
| raytrace | 4,945,695 / 467 / 0.01% / 78 | 34,038,136 / 10,705,873 / 31.45% |
| deltablue | 151,059 / 19,738 / 13.07% / 29 | 21,400,155 / 6,127,829 / 28.63% |
| earley-boyer | 376,974 / 179,463 / 47.61% / 24 | 63,238,533 / 1,041,851 / 1.65% |

`objects/*` family: **0 reads recorded on the JIT build** for every row
(`compound_assign`, `warm_store`, `many_objects_read`, `proto_read`, `own_read`,
`destructure`, `spread_assign`); `--jitless` mostly 0 too (canonical loops still
use the register tier) or a single site that latches non-Number.

The default-build numbers are the ones that matter, and they are the wrong ones:
the earley-boyer 47.6% is 47.6% of a small interpreted subset, while the row's
hot reads (~63M at full interpretation) run compiled and are unrecorded.

## Why the recorder is blind to the hot reads

Two independent bypasses:

1. **Compiled bodies.** A compiled `Op::MemberRead` *hit* executes inline and
   calls no helper; only a miss calls `fill_member_read_record` (cold). So the
   hot, cached reads never reach any recording point.
2. **The register/leaf tier.** Even interpreted, a canonical `for` loop is
   lowered to a `RunRegBody` step whose named read is `LeafOp::GetMemberName` /
   `GetMemberNameLocal`, not `Step::GetMemberName`. So the recorder sees only
   non-canonical/per-step code and warmup stragglers.

Feeding the compiled hot read the type would mean recording on the inline read —
a per-read cost, which is exactly what the typed-read scheme was meant to avoid
(the circularity is the blocker).

## Cost

Same-binary seam A/B on the JIT build, Octane best-of-5:

| row | seam off | seam on | delta |
|---|---|---|---|
| raytrace | 401 | 395 | −1.5% |
| deltablue | 649 | 637 | −1.8% |
| earley-boyer | 560 | 573 | +2.3% |
| geomean | 526.3 | 524.4 | −0.4% (noise) |

Recording is cheap where it fires because it fires on the interpreted subset, not
the hot compiled reads. Cost is not the problem; coverage is.

## Verdict

**C (guard + unbox) is not worth building as scoped.** The prerequisite generation
bump is absent (a type change does not bump), so a typed read needs a value-tag
guard + deopt. And the feedback cannot reach the tier that would consume it
cheaply: the hot compiled reads are invisible, and even the fully-interpreted
ceiling leaves >2/3 of reads at non-Number sites. Recording here is only useful as
a measurement seam, which is what it is.
