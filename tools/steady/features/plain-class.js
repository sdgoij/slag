class C {
  m(x) {
    return x + 1;
  }
}

var s = 0;
for (var i = 0; i < 3000000; i++) {
  s = (s + new C().m(i)) | 0;
}
console.log(s);
