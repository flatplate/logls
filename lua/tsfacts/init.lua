-- tsfacts as a Neovim (0.11+) language server for TypeScript and Go: go to
-- definition and find references, computed by the Datalog rules in
-- tsfacts/rules.
--
--   require('tsfacts').setup()            -- defaults below
--   require('tsfacts').setup({ keymaps = false, filetypes = { 'go' } })
--
-- The server indexes the whole workspace the first time (n8n: ~7s) and caches
-- it; later starts take under a second. Unsaved edits in open buffers and
-- files changed on disk (a `git pull`) are followed.

local M = {}

-- The plugin's root: this file is <root>/lua/tsfacts/init.lua.
local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':h:h:h')

M.defaults = {
  -- The server binary; build.lua builds it here when the plugin is installed.
  cmd = { root .. '/target/release/tsfacts', '--lsp' },
  filetypes = { 'typescript', 'typescriptreact', 'go' },
  -- The workspace root, not the nearest package: modules resolve across it.
  -- (For Go, the nearest go.work or go.mod: packages of other modules in the
  -- same repository resolve only if they are under it.)
  root_markers = { 'pnpm-workspace.yaml', 'lerna.json', 'nx.json', 'go.work', 'go.mod', '.git', 'tsconfig.json' },
  -- <leader>td / <leader>tr: definition / references from tsfacts alone,
  -- when another TypeScript or Go server is attached too. The default LSP
  -- mappings (<C-]>, grr) ask every attached server. false: no mappings.
  keymaps = { definition = '<leader>td', references = '<leader>tr' },
}

--- Build the server: `cargo build --release -p tsfacts` in the plugin root.
--- Returns true on success.
function M.build()
  local result = vim.system({ 'cargo', 'build', '--release', '-p', 'tsfacts' }, { cwd = root }):wait()
  if result.code ~= 0 then
    vim.notify('tsfacts: build failed\n' .. (result.stderr or ''), vim.log.levels.ERROR)
    return false
  end
  return true
end

local function request(method)
  return function()
    local client = vim.lsp.get_clients({ bufnr = 0, name = 'tsfacts' })[1]
    if not client then
      vim.notify('tsfacts is not attached', vim.log.levels.WARN)
      return
    end
    local params = vim.lsp.util.make_position_params(0, client.offset_encoding)
    params.context = { includeDeclaration = true }
    client:request(method, params, function(err, result)
      if err then
        vim.notify('tsfacts: ' .. err.message, vim.log.levels.ERROR)
        return
      end
      if not result or vim.tbl_isempty(result) then
        vim.notify('tsfacts: nothing found')
        return
      end
      if method == 'textDocument/definition' and #result == 1 then
        vim.lsp.util.show_document(result[1], client.offset_encoding, { focus = true })
        return
      end
      local items = vim.lsp.util.locations_to_items(result, client.offset_encoding)
      vim.fn.setqflist({}, ' ', { title = 'tsfacts', items = items })
      vim.cmd('botright copen')
    end)
  end
end

function M.restart()
  for _, client in ipairs(vim.lsp.get_clients({ name = 'tsfacts' })) do
    client:stop()
  end
  vim.lsp.enable('tsfacts', false)
  vim.defer_fn(function()
    vim.lsp.enable('tsfacts')
  end, 500)
end

function M.setup(opts)
  opts = vim.tbl_deep_extend('force', M.defaults, opts or {})
  if vim.fn.executable(opts.cmd[1]) == 0 then
    vim.notify('tsfacts: no server at ' .. opts.cmd[1] .. '; run :TsfactsBuild (needs cargo)', vim.log.levels.WARN)
  end

  vim.lsp.config('tsfacts', {
    cmd = opts.cmd,
    filetypes = opts.filetypes,
    root_markers = opts.root_markers,
  })
  vim.lsp.enable('tsfacts')

  vim.api.nvim_create_user_command('TsfactsRestart', M.restart, { desc = 'Restart the tsfacts server' })
  vim.api.nvim_create_user_command('TsfactsBuild', function()
    vim.notify('tsfacts: building…')
    if M.build() then
      vim.notify('tsfacts: built')
      M.restart()
    end
  end, { desc = 'Build the tsfacts server' })

  if opts.keymaps then
    if opts.keymaps.definition then
      vim.keymap.set('n', opts.keymaps.definition, request('textDocument/definition'), { desc = 'tsfacts: definition' })
    end
    if opts.keymaps.references then
      vim.keymap.set('n', opts.keymaps.references, request('textDocument/references'), { desc = 'tsfacts: references' })
    end
  end
end

return M
