var o = { a: 0, b: 0, c: 0, d: 0, e: 0, f: 0, g: 0, h: 0 };
for (var i = 0; i < 2000000; i++) {
  o.a = i;
  o.b = i + 1;
  o.c = i + 2;
  o.d = i + 3;
  o.e = i + 4;
  o.f = i + 5;
  o.g = i + 6;
  o.h = i + 7;
}
console.log(o.a + o.h);
