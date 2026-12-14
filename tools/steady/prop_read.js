var o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
var s = 0;
for (var i = 0; i < 2000000; i++) {
  s += o.a + o.b + o.c + o.d + o.e + o.f + o.g + o.h;
}
console.log(s);
