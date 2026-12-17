local M = {}

M.config = {
  bin = "conduit",
  limit = 25,
  float_border = "rounded",
}

local function run_json(args, cb)
  local cmd = vim.list_extend({ M.config.bin }, args)
  if vim.system then
    vim.system(cmd, { text = true }, function(res)
      vim.schedule(function()
        if res.code ~= 0 then
          cb(nil, (res.stderr ~= "" and res.stderr or ("conduit exited with code " .. tostring(res.code))))
          return
        end
        local ok, decoded = pcall(vim.json.decode, res.stdout)
        if not ok then
          cb(nil, "failed to parse JSON from conduit: " .. tostring(decoded))
          return
        end
        cb(decoded, nil)
      end)
    end)
  else
    local output = vim.fn.system(cmd)
    if vim.v.shell_error ~= 0 then
      cb(nil, output)
      return
    end
    local ok, decoded = pcall(vim.json.decode, output)
    if not ok then
      cb(nil, "failed to parse JSON from conduit: " .. tostring(decoded))
      return
    end
    cb(decoded, nil)
  end
end

local function open_float(title, lines)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].filetype = "markdown"

  local width = math.min(84, math.max(48, math.floor(vim.o.columns * 0.65)))
  local height = math.min(#lines + 2, math.floor(vim.o.lines * 0.7))
  local row = math.floor((vim.o.lines - height) / 2)
  local col = math.floor((vim.o.columns - width) / 2)

  local win = vim.api.nvim_open_win(buf, true, {
    relative = "editor",
    width = width,
    height = height,
    row = row,
    col = col,
    style = "minimal",
    border = M.config.float_border,
    title = " " .. title .. " ",
    title_pos = "center",
  })

  vim.keymap.set("n", "q", function()
    if vim.api.nvim_win_is_valid(win) then
      vim.api.nvim_win_close(win, true)
    end
  end, { buffer = buf, silent = true, nowait = true })

  vim.keymap.set("n", "<Esc>", function()
    if vim.api.nvim_win_is_valid(win) then
      vim.api.nvim_win_close(win, true)
    end
  end, { buffer = buf, silent = true, nowait = true })
end

function M.status()
  run_json({ "status", "--json" }, function(status, err)
    if err or not status then
      vim.notify("Conduit status error: " .. tostring(err), vim.log.levels.ERROR)
      return
    end

    run_json({ "daemon", "status", "--json" }, function(daemon, _derr)
      local pl = status.project_link
      local cs = status.cache_stats or {}
      local lines = {
        "# Conduit MCP Hub Status",
        "",
        string.format("- **Config**: `%s` (%s)", status.config_path or "?", status.config_present and "present" or "defaults"),
        string.format("- **Daemon**: %s (`%s`)", (daemon and daemon.running) and "running" or "stopped", (daemon and daemon.socket_path) or "n/a"),
        string.format(
          "- **Project Link**: %s",
          pl and string.format("`%s` (%s)", pl.project or "unnamed", pl.path or "") or "none"
        ),
        string.format("- **Skills Found**: %d", status.skills_found or 0),
        string.format("- **MCP Servers**: %d", status.mcp_servers or 0),
        string.format(
          "- **SchemaCache**: %d tool(s) across %d server(s), %d skill(s), %d FTS row(s)",
          cs.mcp_tools_count or 0,
          cs.mcp_servers_count or 0,
          cs.skills_count or 0,
          cs.fts_rows_count or 0
        ),
      }
      open_float("Conduit Status", lines)
    end)
  end)
end

local function open_telescope_picker(query, results)
  local pickers = require("telescope.pickers")
  local finders = require("telescope.finders")
  local conf = require("telescope.config").values
  local actions = require("telescope.actions")
  local action_state = require("telescope.actions.state")
  local previewers = require("telescope.previewers")

  pickers
    .new({}, {
      prompt_title = query ~= "" and ("Conduit Search: " .. query) or "Conduit Catalog",
      finder = finders.new_table({
        results = results,
        entry_maker = function(item)
          local badge = item.pinned and "*" or " "
          local display = string.format("%s [%s] %s (%.1f) — %s", badge, item.kind or "item", item.id or "", item.score or 0, item.summary or "")
          return {
            value = item,
            display = display,
            ordinal = string.format("%s %s %s", item.id or "", item.kind or "", item.summary or ""),
          }
        end,
      }),
      sorter = conf.generic_sorter({}),
      previewer = previewers.new_buffer_previewer({
        title = "Details",
        define_preview = function(self, entry)
          local item = entry.value
          local lines = {
            "ID:      " .. tostring(item.id or ""),
            "Kind:    " .. tostring(item.kind or ""),
            "Score:   " .. string.format("%.2f", item.score or 0),
            "Pinned:  " .. tostring(item.pinned == true),
          }
          if item.server then
            table.insert(lines, "Server:  " .. tostring(item.server))
          end
          table.insert(lines, "")
          table.insert(lines, "Summary:")
          for line in tostring(item.summary or ""):gmatch("[^\r\n]+") do
            table.insert(lines, "  " .. line)
          end
          vim.api.nvim_buf_set_lines(self.state.bufnr, 0, -1, false, lines)
        end,
      }),
      attach_mappings = function(prompt_bufnr)
        actions.select_default:replace(function()
          actions.close(prompt_bufnr)
          local selection = action_state.get_selected_entry()
          if selection and selection.value and selection.value.id then
            vim.fn.setreg("+", selection.value.id)
            vim.fn.setreg('"', selection.value.id)
            vim.notify("Yanked Conduit ID: " .. selection.value.id, vim.log.levels.INFO)
          end
        end)
        return true
      end,
    })
    :find()
end

function M.search(query)
  local execute = function(q)
    run_json({ "search", q or "", "--limit", tostring(M.config.limit), "--json" }, function(results, err)
      if err or not results then
        vim.notify("Conduit search error: " .. tostring(err), vim.log.levels.ERROR)
        return
      end
      if #results == 0 then
        vim.notify("Conduit: no results for '" .. (q or "") .. "'", vim.log.levels.INFO)
        return
      end

      local has_telescope = pcall(require, "telescope.pickers")
      if has_telescope then
        open_telescope_picker(q or "", results)
        return
      end

      vim.ui.select(results, {
        prompt = "Conduit Search Results:",
        format_item = function(item)
          return string.format("[%s] %s — %s", item.kind or "item", item.id or "", item.summary or "")
        end,
      }, function(choice)
        if choice and choice.id then
          vim.fn.setreg("+", choice.id)
          vim.fn.setreg('"', choice.id)
          vim.notify("Yanked Conduit ID: " .. choice.id, vim.log.levels.INFO)
        end
      end)
    end)
  end

  if query ~= nil then
    execute(query)
  else
    vim.ui.input({ prompt = "Conduit Search: " }, function(input)
      if input ~= nil then
        execute(input)
      end
    end)
  end
end

function M.setup(opts)
  M.config = vim.tbl_deep_extend("force", M.config, opts or {})

  vim.api.nvim_create_user_command("ConduitStatus", function()
    M.status()
  end, { desc = "Show Conduit MCP Hub and daemon status" })

  vim.api.nvim_create_user_command("ConduitSearch", function(cmd_opts)
    local arg = cmd_opts.args
    if arg == "" then
      M.search(nil)
    else
      M.search(arg)
    end
  end, {
    nargs = "?",
    desc = "Search Conduit skills, MCP servers, and cached tools",
  })
end

return M
