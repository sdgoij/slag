var keep = eval;
var s = 0;
for (var i = 0; i < 10000000; i++) {
  s = (s + i) | 0;
}
console.log(s + (typeof keep).length);
