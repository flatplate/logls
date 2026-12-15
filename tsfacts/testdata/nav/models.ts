export interface Named {
  name: string;
}

export interface Animal extends Named {
  legs: number;
  speak(): string;
}

export class Repo {
  items: Item[] = [];
  find(id: string): Item {
    return this.items[0];
  }
  async load(): Promise<Item> {
    return this.find('x');
  }
}

export class Item {
  id = '';
  owner: Owner | undefined;
}

export type Owner = { email: string; repo: Repo };

export enum Level {
  Low,
  High = 2,
}

export class Base {
  base() {
    return 1;
  }
  shared() {
    return 1;
  }
}

export function makeRepo(): Repo {
  return new Repo();
}
