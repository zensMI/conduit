# conduit.nvim

Neovim integration for [Conduit](https://github.com/zensMI/conduit), the Global Meta-MCP Router.

## Features

- `:ConduitStatus` — Opens a floating window summarizing config path, background daemon state, active `conduit.md` project link, skills count, MCP servers, and `SchemaCache` stats.
- `:ConduitSearch [query]` — Queries `conduit search --json` and displays results in a **Telescope** picker (with a built-in `vim.ui.select` fallback when Telescope is not installed). Selecting an entry yanks its skill/tool ID to the clipboard (`+` and `"` registers).

## Installation (`lazy.nvim`)

```lua
{
  "zensMI/conduit",
  subdir = "integrations/neovim",
  dependencies = {
    "nvim-telescope/telescope.nvim", -- optional, for Telescope picker
  },
  config = function()
    require("conduit").setup({
      bin = "conduit",
      limit = 25,
      float_border = "rounded",
    })
  end,
  keys = {
    { "<leader>cs", "<cmd>ConduitSearch<cr>", desc = "Conduit Search" },
    { "<leader>cS", "<cmd>ConduitStatus<cr>", desc = "Conduit Status" },
  },
}
```

## Commands

- `:ConduitStatus` — Show Conduit status float (`q` or `<Esc>` to close).
- `:ConduitSearch` — Prompt for a search query.
- `:ConduitSearch <query>` — Search immediately for `<query>`.
