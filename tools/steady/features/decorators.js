var calls = 0;

function dec(value, context) {
  calls++;
  return value;
}

class C {
  @dec m(x) {
    return x + 1;
  }
  @dec static sm(x) {
    return x + 2;
  }
}

var s = 0;
for (var i = 0; i < 3000000; i++) {
  s = (s + new C().m(i)) | 0;
}
console.log(s + calls);
