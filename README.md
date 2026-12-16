# logls

A language server written in Datalog: go to definition and find references
for **TypeScript** and **Go**, as rules over tree-sitter syntax trees, with no
compiler or type checker involved.

- `src/`: **tslog**, a small Datalog engine (stratified negation, semi-naive
  evaluation, indexed joins, magic sets, external functions).
- `tsfacts/`: turns source files into facts and answers queries with the rules
  in `tsfacts/rules` (`nav.dl` for TypeScript, `modules.dl` for module
  resolution, `go.dl` for Go). It runs as a CLI or as a language server.
- `lua/tsfacts`: the Neovim plugin.

## Neovim

Needs Neovim 0.11+ and a Rust toolchain (`cargo`). The server is built when
the plugin is installed.

With [lazy.nvim](https://github.com/folke/lazy.nvim):

```lua
{
  'flatplate/logls',
  main = 'tsfacts',
  ft = { 'typescript', 'typescriptreact', 'go' },
  opts = {},
}
```

Or by hand, after cloning and running `cargo build --release -p tsfacts`:

```lua
vim.opt.rtp:append('/path/to/logls')
require('tsfacts').setup()
```

Then the usual LSP mappings work: `<C-]>` / `gd` for the definition, `grr` for
references. `<leader>td` and `<leader>tr` ask tsfacts alone, which helps when
another TypeScript or Go server is attached too.

Options (shown with their defaults):

```lua
require('tsfacts').setup({
  cmd = { '<plugin>/target/release/tsfacts', '--lsp' },
  filetypes = { 'typescript', 'typescriptreact', 'go' },
  root_markers = { 'pnpm-workspace.yaml', 'lerna.json', 'nx.json', 'go.work', 'go.mod', '.git', 'tsconfig.json' },
  keymaps = { definition = '<leader>td', references = '<leader>tr' },  -- false: none
})
```

Commands: `:TsfactsRestart` to start the server again, and `:TsfactsBuild`
to rebuild it.

Unsaved edits in open buffers are followed. Files changed on disk (a save
elsewhere, a `git pull`, a branch switch) are picked up as they change, when
Neovim watches files for the server (by default on macOS and Windows; on
Linux it needs `inotifywait`).

## Indexing and the cache

The first start indexes the whole workspace: a few seconds on a large monorepo
(7 s for n8n, about 10k files). The facts are then written to a cache file,
with indexes, and the server answers from that file memory-mapped. The OS
pages in what lookups touch, so the server process itself stays small: about
25 MB on n8n, where holding everything on the heap took 2.6 GB. The cache
file is 800 MB there.

The next start checks every file against the cache's manifest, the way git
checks its index: the same size and modification time means unchanged, and
other files are hashed. Files that changed, appeared or disappeared since
(after a `git pull`, say) are indexed again on top of the cache. If a
`tsconfig`, `package.json` or `go.mod` changed, if many files did, or if the
server was rebuilt, everything is indexed again. A start from the cache takes
under a second on n8n.

The cache is in `$XDG_CACHE_HOME/logls` (`~/.cache/logls`), one file per
workspace root. Set `LOGLS_CACHE_DIR` to put it elsewhere, or `LOGLS_CACHE=off`
to index in memory every time.

## CLI

```sh
cargo build --release -p tsfacts
target/release/tsfacts --def src/main.ts:10:5 .     # go to definition
target/release/tsfacts --refs src/main.ts:10:5 .    # find references
target/release/tsfacts --rules my.dl .              # run your own rules over the facts
target/release/tsfacts .                            # dump the facts
```

## What it does not do

There is no type checker, so a member access resolves only when the
receiver's type is written down somewhere the rules can read it: an
annotation, `new T()`, a return type, a struct literal, `var x T`.

Code outside the repository is read too: TypeScript packages in
`node_modules` (and `@types`) as far as imports reach them, when indexing; Go
packages (the standard library, the module cache) the first time a query
reaches one, so startup indexes only the repository itself. The headers of the rule files list what else is
missing.
