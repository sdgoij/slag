//! The test262 `$262.agent` host API.
//!
//! `atomicsHelper.js` drives worker threads through `$262.agent`:
//! `start`, `broadcast`, `getReport`, `sleep`, `monotonicNow`, and the
//! worker-side `receiveBroadcast`/`report`/`leaving`. The threads are real
//! OS agents sharing `SharedArrayBuffer` blocks, which is why this module is
//! behind the `workers` feature.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::object::JsObject;
use crux::string::JsString;
use crux::typed_array::SharedBuffer;
use crux::value::{Value, ValueKind};

use crate::agent::Agent;

/// Per-worker setup the host supplies: the runtime cannot name the JIT crate,
/// so the host installs it (and any GC mode) on the fresh worker agent.
pub type WorkerInit = Arc<dyn Fn(&mut Agent) -> Result<(), JsError> + Send + Sync>;

/// Install `$262.agent` on the main agent, creating `$262` first when needed.
/// `init` runs on every worker agent before its realm is initialized.
pub fn install(agent: &mut Agent, init: Option<WorkerInit>) -> Result<(), JsError> {
    crate::test262_host::install(agent)?;
    let hub = Arc::new(AgentHub::new());
    install_agent_api(agent, hub, init)
        .map_err(|message| JsError::new(ErrorKind::TypeError, message))
}

/// The per-fixture hub the `$262.agent` host API (`atomicsHelper.js`)
/// runs on: worker threads report, sleep, and receive broadcasts through
/// it, and the main thread starts them and drains their reports. The
/// control protocol is Rust-side (mutex + condvar) rather than a shared
/// control buffer, because the workers are real OS threads with their own
/// agents.
struct AgentHub {
    /// Worker reports in arrival order, drained by `getReport`.
    reports: Mutex<VecDeque<String>>,
    /// The broadcast to deliver to the workers.
    broadcast: Mutex<BroadcastSlot>,
    /// Per-worker state, index-aligned with the spawned threads.
    workers: Mutex<Vec<WorkerState>>,
    /// Signalled when a new broadcast is ready or a worker consumes one.
    broadcast_cv: Condvar,
    /// Signalled when a worker thread is running (`start` blocks on it).
    ready_cv: Condvar,
    /// The monotonic clock epoch backing `monotonicNow`.
    epoch: std::time::Instant,
}

struct BroadcastSlot {
    /// Increments per `broadcast` call; each worker delivers a new
    /// generation exactly once.
    generation: u64,
    /// The shared byte block and its length to deliver.
    block: Option<(SharedBuffer, usize)>,
    /// The broadcast id (an Int32/BigInt value as a number).
    id: f64,
}

#[derive(Default)]
struct WorkerState {
    /// Set once the worker thread has installed its globals and is
    /// running the script (spec: `start` blocks until the agent is
    /// running).
    ready: bool,
    /// The highest broadcast generation this worker has delivered.
    consumed_gen: u64,
    /// `$262.agent.leaving()` was called (or the worker errored).
    done: bool,
    /// The worker's script error, surfaced by `getReport` when the report
    /// queue is empty so a fixture spinning on getReport fails with a
    /// message instead of hanging.
    error: Option<String>,
}

impl AgentHub {
    fn new() -> Self {
        AgentHub {
            reports: Mutex::new(VecDeque::new()),
            broadcast: Mutex::new(BroadcastSlot {
                generation: 0,
                block: None,
                id: 0.0,
            }),
            workers: Mutex::new(Vec::new()),
            broadcast_cv: Condvar::new(),
            ready_cv: Condvar::new(),
            epoch: std::time::Instant::now(),
        }
    }
}

/// The `$262.agent.sleep` duration (main and worker share the builtin):
/// ToNumber, NaN → 0, clamped to ≥ 0.
fn sleep_ms(agent: &mut Agent, value: &Value) -> Result<u64, JsError> {
    let ms = crate::context::to_number(agent, value)?;
    Ok(if ms.is_nan() || ms <= 0.0 { 0.0 } else { ms } as u64)
}

/// The host `sleep` builtin (shared by the main and worker agents).
fn agent_sleep_builtin(agent: &Agent) -> Result<Handle<Function>, JsError> {
    create_host_builtin(
        agent,
        "sleep",
        1,
        Box::new(|_agent, _, args| {
            let agent = crate::context::callback_agent(_agent)?;
            let ms = sleep_ms(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
            std::thread::sleep(std::time::Duration::from_millis(ms));
            Ok(Value::Undefined)
        }),
    )
}

/// The `monotonicNow` builtin: the hub epoch as a DOMHighResTimeStamp
/// (sub-millisecond monotonic milliseconds).
fn monotonic_now_builtin(agent: &Agent, hub: &Arc<AgentHub>) -> Result<Handle<Function>, JsError> {
    let hub = hub.clone();
    create_host_builtin(
        agent,
        "monotonicNow",
        0,
        Box::new(move |_agent, _, _| Ok(Value::Number(hub.epoch.elapsed().as_secs_f64() * 1000.0))),
    )
}

/// Create a native host closure with `%Function.prototype%` as its
/// prototype (CreateBuiltinFunction, spec 10.2.4): off-table host
/// functions otherwise get no prototype and lack `bind`/`call`/`apply`/
/// `toString` (the atomicsHelper getReport wrapper binds `getReport`).
fn create_host_builtin(
    agent: &Agent,
    name: &str,
    length: u64,
    call: crux::function::NativeFn,
) -> Result<Handle<Function>, JsError> {
    let realm = agent.current_realm()?;
    let function_proto = realm
        .intrinsics
        .get("%Function.prototype%")
        .and_then(|value| crate::context::as_object(&value));
    Function::create_builtin(
        Some(JsString::from_utf8(name)),
        length,
        call,
        None,
        function_proto,
    )
}

/// Install `$262.agent` on the main agent: `start` spawns a worker
/// thread, `broadcast` delivers a SharedArrayBuffer block to every worker
/// and blocks until all have received it, `getReport` drains the shared
/// report queue (null when empty), plus `sleep`/`monotonicNow`. The
/// atomicsHelper fixtures build `safeBroadcast`, `waitUntil`, and the
/// `getReport` polling wrapper on top of this surface.
fn install_agent_api(
    agent: &mut Agent,
    hub: Arc<AgentHub>,
    init: Option<WorkerInit>,
) -> Result<(), String> {
    let realm = agent.current_realm().map_err(|e| e.message.clone())?;
    let dollar_two_six_two = realm
        .global_object
        .get(&JsString::from_utf8("$262"))
        .map_err(|e| e.message.clone())?;
    let ValueKind::Object(dollar_two_six_two_obj) = dollar_two_six_two.kind() else {
        return Err("$262 is not an object".into());
    };
    let agent_obj = JsObject::ordinary_object_create(None);

    // `start(script)` (test262 host spec): run the script in a concurrent
    // agent and block until that agent is running. The worker runs a
    // fresh agent with `$262.agent` installed, then a delivery loop that
    // hands broadcasts to its receiver and drains its jobs until
    // `leaving()`.
    let start_hub = hub.clone();
    let start =
        create_host_builtin(
            agent,
            "start",
            1,
            Box::new(move |_agent, _, args| {
                let agent = crate::context::callback_agent(_agent)?;
                let source = args.first().cloned().unwrap_or(Value::Undefined);
                let text = crate::context::to_string(agent, &source)?.to_string_lossy();
                let index = {
                    let mut workers = start_hub.workers.lock().map_err(|_| {
                        JsError::new(ErrorKind::TypeError, "agent hub poisoned".into())
                    })?;
                    let index = workers.len();
                    workers.push(WorkerState::default());
                    index
                };
                let worker_hub = start_hub.clone();
                let worker_init = init.clone();
                std::thread::spawn(move || worker_main(worker_hub, index, text, worker_init));
                let mut workers = start_hub
                    .workers
                    .lock()
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
                while !workers[index].ready {
                    workers = start_hub.ready_cv.wait(workers).map_err(|_| {
                        JsError::new(ErrorKind::TypeError, "agent hub poisoned".into())
                    })?;
                }
                Ok(Value::Undefined)
            }),
        )
        .map_err(|e| e.message.clone())?;

    // `broadcast(sab, id)` (test262 host spec): deliver the block to all
    // concurrent agents and block until every one has retrieved the
    // message (a worker that already left is excused, so a dead agent
    // does not hang the fixture forever).
    let broadcast_hub = hub.clone();
    let broadcast = create_host_builtin(
        agent,
        "broadcast",
        2,
        Box::new(move |_agent, _, args| {
            let agent = crate::context::callback_agent(_agent)?;
            let Some(sab) = args.first() else {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "broadcast requires a SharedArrayBuffer".into(),
                ));
            };
            let ValueKind::Object(sab_obj) = sab.kind() else {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "broadcast requires a SharedArrayBuffer".into(),
                ));
            };
            let state = agent.buffer_state(sab_obj.id()).ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    "broadcast requires a SharedArrayBuffer".into(),
                )
            })?;
            if !state.is_shared {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "broadcast requires a SharedArrayBuffer".into(),
                ));
            }
            let block = state.shared.clone();
            let byte_length = state.byte_length;
            drop(state);
            let id_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
            let id = crate::context::to_number(agent, &id_arg)?;
            let id = if id.is_nan() { 0.0 } else { id };
            let generation = {
                let mut slot = broadcast_hub
                    .broadcast
                    .lock()
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
                slot.generation += 1;
                slot.block = Some((block, byte_length));
                slot.id = id;
                slot.generation
            };
            broadcast_hub.broadcast_cv.notify_all();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                {
                    let workers = broadcast_hub.workers.lock().map_err(|_| {
                        JsError::new(ErrorKind::TypeError, "agent hub poisoned".into())
                    })?;
                    if workers
                        .iter()
                        .all(|worker| worker.consumed_gen >= generation || worker.done)
                    {
                        break;
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "broadcast timed out waiting for agents".into(),
                    ));
                }
                let workers = broadcast_hub
                    .workers
                    .lock()
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
                let (guard, _) = broadcast_hub
                    .broadcast_cv
                    .wait_timeout(workers, std::time::Duration::from_millis(100))
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
                drop(guard);
            }
            Ok(Value::Undefined)
        }),
    )
    .map_err(|e| e.message.clone())?;

    // `getReport()`: the next worker report, or null when none is
    // pending. A dead worker's error is returned once so the fixture's
    // polling wrapper terminates with a descriptive failure.
    let get_report_hub = hub.clone();
    let get_report = create_host_builtin(
        agent,
        "getReport",
        0,
        Box::new(move |_agent, _, _| {
            let mut reports = get_report_hub
                .reports
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
            if let Some(report) = reports.pop_front() {
                return Ok(Value::String(Handle::new(JsString::from_utf8(&report))));
            }
            let mut workers = get_report_hub
                .workers
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
            for worker in workers.iter_mut() {
                if let Some(error) = worker.error.take() {
                    return Ok(Value::String(Handle::new(JsString::from_utf8(&format!(
                        "[agent error] {error}"
                    )))));
                }
            }
            Ok(Value::Null)
        }),
    )
    .map_err(|e| e.message.clone())?;

    let sleep = agent_sleep_builtin(agent).map_err(|e| e.message.clone())?;
    let monotonic_now = monotonic_now_builtin(agent, &hub).map_err(|e| e.message.clone())?;
    for (name, func) in [
        ("start", start),
        ("broadcast", broadcast),
        ("getReport", get_report),
        ("sleep", sleep),
        ("monotonicNow", monotonic_now),
    ] {
        agent_obj
            .create_data_property(&JsString::from_utf8(name), Value::Function(func))
            .map_err(|e| e.message.clone())?;
    }
    dollar_two_six_two_obj
        .set(
            &JsString::from_utf8("agent"),
            Value::Object(agent_obj),
            true,
        )
        .map_err(|e| e.message.clone())?;
    Ok(())
}

/// The worker-side `$262.agent`: `receiveBroadcast` stores the receiver
/// on the realm's `$262` object (the delivery loop reads it back),
/// `report` pushes into the shared queue, and `leaving` marks the worker
/// done so its thread can exit.
fn install_worker_agent_api(
    agent: &mut Agent,
    hub: &Arc<AgentHub>,
    index: usize,
) -> Result<(), JsError> {
    let realm = agent.current_realm()?;
    let global = realm.global_object;
    let d262 = JsObject::ordinary_object_create(None);
    let agent_obj = JsObject::ordinary_object_create(None);

    let receive_broadcast = create_host_builtin(
        agent,
        "receiveBroadcast",
        1,
        Box::new(|_agent, _, args| {
            let agent = crate::context::callback_agent(_agent)?;
            let receiver = args.first().cloned().unwrap_or(Value::Undefined);
            let realm = agent.current_realm()?;
            let d262 = realm.global_object.get(&JsString::from_utf8("$262"))?;
            let ValueKind::Object(d262_obj) = d262.kind() else {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "worker $262 is not an object".into(),
                ));
            };
            d262_obj.set(&JsString::from_utf8("__receiver"), receiver, true)?;
            Ok(Value::Undefined)
        }),
    )?;

    let report_hub = hub.clone();
    let report = create_host_builtin(
        agent,
        "report",
        1,
        Box::new(move |_agent, _, args| {
            let agent = crate::context::callback_agent(_agent)?;
            let message = args.first().cloned().unwrap_or(Value::Undefined);
            let text = crate::context::to_string(agent, &message)?.to_string_lossy();
            report_hub
                .reports
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?
                .push_back(text);
            Ok(Value::Undefined)
        }),
    )?;

    let leaving_hub = hub.clone();
    let leaving = create_host_builtin(
        agent,
        "leaving",
        0,
        Box::new(move |_agent, _, _| {
            let mut workers = leaving_hub
                .workers
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
            workers[index].done = true;
            leaving_hub.broadcast_cv.notify_all();
            Ok(Value::Undefined)
        }),
    )?;

    let sleep = agent_sleep_builtin(agent)?;
    let monotonic_now = monotonic_now_builtin(agent, hub)?;
    for (name, func) in [
        ("receiveBroadcast", receive_broadcast),
        ("report", report),
        ("sleep", sleep),
        ("leaving", leaving),
        ("monotonicNow", monotonic_now),
    ] {
        agent_obj.create_data_property(&JsString::from_utf8(name), Value::Function(func))?;
    }
    d262.create_data_property(&JsString::from_utf8("agent"), Value::Object(agent_obj))?;
    global.create_data_property(&JsString::from_utf8("$262"), Value::Object(d262))?;
    Ok(())
}

/// One worker thread: a fresh agent with `$262.agent` installed, running
/// the fixture's script, then a loop that delivers each broadcast to the
/// registered receiver and services the agent's job queue (async
/// receivers and cross-thread `waitAsync` resolutions) until `leaving()`.
fn worker_main(hub: Arc<AgentHub>, index: usize, source: String, init: Option<WorkerInit>) {
    let result = (|| -> Result<(), JsError> {
        let mut agent = Agent::new();
        agent.can_block = true;
        if let Some(init) = init {
            init(&mut agent)?;
        }
        agent.initialize_host_defined_realm()?;
        install_worker_agent_api(&mut agent, &hub, index)?;
        {
            let mut workers = hub
                .workers
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
            workers[index].ready = true;
        }
        hub.ready_cv.notify_all();
        agent.run_script(&source)?;
        agent.run_jobs()?;
        let mut last_delivered = 0u64;
        loop {
            if hub
                .workers
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?
                [index]
                .done
            {
                break;
            }
            // A cross-thread waitAsync notify (from the main thread) and
            // the agent's own jobs (timeouts, promise continuations).
            crate::builtins::atomics::service_wait_async(&mut agent)?;
            agent.run_jobs()?;
            let delivery = {
                let slot = hub
                    .broadcast
                    .lock()
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
                if slot.generation > last_delivered {
                    Some((
                        slot.generation,
                        slot.block.clone().map(|(block, len)| (block, len, slot.id)),
                    ))
                } else {
                    None
                }
            };
            if let Some((generation, Some((block, len, id)))) = delivery {
                // Mark the broadcast consumed before the receiver runs:
                // the receiver may block in Atomics.wait, and the main
                // thread's broadcast wait is about delivery, not
                // completion.
                last_delivered = generation;
                {
                    let mut workers = hub.workers.lock().map_err(|_| {
                        JsError::new(ErrorKind::TypeError, "agent hub poisoned".into())
                    })?;
                    workers[index].consumed_gen = generation;
                }
                hub.broadcast_cv.notify_all();
                let sab = crate::builtins::array_buffer::shared_array_buffer_from_block(
                    &mut agent, block, len,
                )?;
                let receiver = {
                    let realm = agent.current_realm()?;
                    let d262 = realm.global_object.get(&JsString::from_utf8("$262"))?;
                    let ValueKind::Object(d262_obj) = d262.kind() else {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "worker $262 is not an object".into(),
                        ));
                    };
                    d262_obj.get(&JsString::from_utf8("__receiver"))?
                };
                if crux::value::is_callable(&receiver) {
                    crate::function::call(
                        &mut agent,
                        &receiver,
                        Value::Undefined,
                        &[sab, Value::Number(id)],
                    )?;
                    agent.run_jobs()?;
                }
            }
            // Wait for the next broadcast or leaving; the 5 ms poll
            // bounds latency while the condvar wakes early on events.
            let workers = hub
                .workers
                .lock()
                .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
            if !workers[index].done
                && hub
                    .broadcast
                    .lock()
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?
                    .generation
                    <= last_delivered
            {
                let (guard, _) = hub
                    .broadcast_cv
                    .wait_timeout(workers, std::time::Duration::from_millis(5))
                    .map_err(|_| JsError::new(ErrorKind::TypeError, "agent hub poisoned".into()))?;
                drop(guard);
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut workers = hub
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        workers[index].error = Some(error.message.clone());
        workers[index].done = true;
        hub.broadcast_cv.notify_all();
    }
}

/// Install a real global `setTimeout` on the harness agent (the CLI
/// embedding has one; the bare test262 agent does not). The atomicsHelper
/// include falls back to a busy microtask loop when `setTimeout` is
/// undefined, which starves the job queue's timeout jobs (the 1 ms
/// `waitAsync` timeouts never fire) — a timer-backing `setTimeout` keeps
/// the async fixtures' polling loops cooperative.
pub fn install_set_timeout(agent: &mut Agent) -> Result<(), JsError> {
    let realm = agent.current_realm()?;
    let global = realm.global_object;
    let set_timeout = create_host_builtin(
        agent,
        "setTimeout",
        1,
        Box::new(|_agent, _, args| {
            let agent = crate::context::callback_agent(_agent)?;
            let callback = args.first().cloned().unwrap_or(Value::Undefined);
            if !crux::value::is_callable(&callback) {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "setTimeout: the callback is not callable".into(),
                ));
            }
            let delay = args.get(1).cloned().unwrap_or(Value::Undefined);
            let delay_ms = sleep_ms(agent, &delay)?;
            let realm = agent.current_realm().ok();
            agent.enqueue_timeout_job(realm, delay_ms, move |agent| {
                crate::function::call(agent, &callback, Value::Undefined, &[])
            });
            Ok(Value::Undefined)
        }),
    )?;
    global.create_data_property(
        &JsString::from_utf8("setTimeout"),
        Value::Function(set_timeout),
    )?;
    Ok(())
}
