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

Commands: `:TsfactsRestart` after files change outside Neovim (unsaved edits
in open buffers are followed), and `:TsfactsBuild` to rebuild the server.

The server indexes the whole workspace when it starts (a few seconds on a
large monorepo), then answers in milliseconds.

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
annotation, `new T()`, a return type, a struct literal, `var x T`. Library
code outside the repository (`node_modules` types, the Go standard library and
dependencies) is not read. The headers of the rule files list what else is
missing.
