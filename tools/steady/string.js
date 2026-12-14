var str = "abcdefghijklmnopqrstuvwxyz012345";
var s = 0;
for (var i = 0; i < 2000000; i++) {
  s += str.charCodeAt(i & 31);
}
console.log(s);
