// Async-function creation and await-resume scheduling.
//
// Each call returns a promise and parks a resume in the await-resume table.
// Slag drains the queued microtasks at the end of each corpus call, inside the
// timed region, so this row measures the park/drain cost; node defers the same
// jobs to its event loop, after the timed call. The completion value is the
// synchronous `s` (zero on every engine), returned before the drain.
async function step(i) {
  var v = await i;
  return v;
}

function bench() {
  var s = 0;
  for (var i = 0; i < 2000; i++) {
    step(i);
  }
  return s;
}
bench();
