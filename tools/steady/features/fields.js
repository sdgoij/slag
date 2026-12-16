class Base {}

class Derived extends Base {
  x = 1;
  y = this.x + 2;
  #p = 4;
  get p() {
    return this.#p;
  }
  constructor(n) {
    super();
    this.n = n;
  }
  sum() {
    return this.x + this.y + this.n + this.p;
  }
}

var s = 0;
for (var i = 0; i < 500000; i++) {
  s = (s + new Derived(i).sum()) | 0;
}
console.log(s);
