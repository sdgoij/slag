eval("var seed = 3");
var s = 0;
for (var i = 0; i < 10000000; i++) {
  s = (s + i + seed) | 0;
}
console.log(s);
