import { readFile } from "fs";

const greeting = "hello";

export function greet(name: string): string {
  return `${greeting}, ${name}`;
}

class Counter {
  count = 0;
  increment() { this.count += 1; }
}

greet("world");
