// Promise record, resolving-function and reaction churn.
//
// Every iteration creates a promise, runs its executor (which allocates the two
// resolving functions and stores them in the promise-state table), settles it,
// and registers a reaction. Slag drains the reactions at the end of each corpus
// call, inside the timed region; node defers them to its event loop, after the
// timed call. The completion value is `s` at return, before the drain: zero on
// every engine.
function bench() {
  var s = 0;
  for (var i = 0; i < 2000; i++) {
    var p = new Promise(function (resolve) { resolve(i); });
    p.then(function (v) { s += v; });
  }
  return s;
}
bench();
