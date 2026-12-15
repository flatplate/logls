import { helper, Shape, renamed as r } from "./lib";

const helper2 = helper;
let total = 0;

function compute(shape: Shape, total: number): number {
  const { a, b: [c] } = { a: 1, b: [2] };
  if (total > 0) {
    let total = a + c;
    return total;
  }
  var hoisted = helper(total) + r;
  return hoisted;
}

class Box<T> {
  value: T;
}
type Alias = Shape;
total = compute(null as any, total) + later();
function later() { for (const item of [1]) { item; } return 1; }
try { later(); } catch (err) { err; }
const f = (y: number) => y + 1, g = z => z;
