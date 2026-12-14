function f(a, b) {
  return a + b;
}
var s = 0;
for (var i = 0; i < 5000000; i++) {
  s = f(s, i) | 0;
}
console.log(s);
