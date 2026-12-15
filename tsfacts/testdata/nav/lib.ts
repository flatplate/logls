export function helper(x: number): number {
  return x * 2;
}

export interface Shape {
  area(): number;
}

const internal = 1;
export { internal as renamed };
