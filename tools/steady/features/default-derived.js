class Base {
  constructor(n) {
    this.n = n;
  }
}

class Derived extends Base {
  x = 1;
}

var s = 0;
for (var i = 0; i < 500000; i++) {
  var d = new Derived(i);
  s = (s + d.x + d.n) | 0;
}
console.log(s);
