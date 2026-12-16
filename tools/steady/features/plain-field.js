class C {
  x = 1;
  constructor(n) {
    this.n = n;
  }
  sum() {
    return this.x + this.n;
  }
}

var s = 0;
for (var i = 0; i < 500000; i++) {
  s = (s + new C(i).sum()) | 0;
}
console.log(s);
