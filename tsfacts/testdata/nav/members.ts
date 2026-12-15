import { Animal, Repo, Level, Base } from './models';

class Service extends Base {
  constructor(private readonly repo: Repo, readonly backup: Repo, plain: number) {
    super();
  }

  shared() {
    return super.shared() + 1;
  }

  async run(pet: Animal) {
    const item = this.repo.find(pet.name);
    const owner = item.owner;
    owner.email;
    (owner ?? item.owner).repo;
    this.backup.items;
    this.base();
    this.shared();
    (pet as Animal).legs;
    pet!.speak();
    const loaded = await this.repo.load();
    loaded.id;
    this.plain;
    return Level.High;
  }
}

function make(): Repo {
  return new Repo();
}

const svc = new Service(make(), new Repo(), 1);
svc.run;
make().find;

import * as models from './models';
const viaNs = models.makeRepo();
viaNs.find;
new models.Item().owner;

import Store from './store';
import settings from './settings';
import anon from './anon';
import { default as Renamed } from './store';
export { default as Reexported } from './settings';
new Store().save;
settings.save;
anon.flush;
Renamed;
