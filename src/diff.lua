-- The view of `miso diff`: nvim's own directory diff, and a few keys to go through the files.
-- MISO_DIFF_LEFT and MISO_DIFF_RIGHT are the two folders to compare.
vim.cmd.packadd("nvim.difftool")

local keys = " Tab next file · Shift-Tab previous · Enter open · ]c [c change · q quit"

-- (the two sides of a file are set up a moment after it is opened)
local function first_change()
  vim.defer_fn(function()
    if vim.wo.diff then pcall(vim.cmd, "silent! normal! gg]c") end
  end, 60)
end

-- the next or the previous file of the list, around its ends
local function go(step)
  local list = vim.fn.getqflist({ idx = 0, size = 0 })
  if list.size > 1 then
    vim.cmd.cc((list.idx - 1 + step) % list.size + 1)
    first_change()
  end
end

-- on each buffer: a global key would lose to those of the user's configuration
local function map(buf)
  local function set(key, action, desc)
    vim.keymap.set("n", key, action, { buffer = buf, desc = "miso diff: " .. desc, nowait = true })
  end
  set("<Tab>", function() go(1) end, "next file")
  set("<S-Tab>", function() go(-1) end, "previous file")
  set("q", "<Cmd>confirm qall<CR>", "quit")
end

vim.api.nvim_create_autocmd("BufEnter", {
  callback = function(ev)
    -- once the other handlers of the buffer have run; the files and the list, not a popup
    vim.schedule(function()
      if vim.api.nvim_buf_is_valid(ev.buf) and vim.list_contains({ "", "quickfix" }, vim.bo[ev.buf].buftype) then map(ev.buf) end
    end)
  end,
})

require("difftool").open(vim.env.MISO_DIFF_LEFT, vim.env.MISO_DIFF_RIGHT)

for _, win in ipairs(vim.api.nvim_list_wins()) do
  map(vim.api.nvim_win_get_buf(win))
  -- the list: as high as it needs, with the keys above it
  if vim.fn.win_gettype(win) == "quickfix" then
    vim.api.nvim_win_set_height(win, math.min(10, vim.fn.getqflist({ size = 0 }).size + 1))
    local function show()
      if vim.api.nvim_win_is_valid(win) then vim.wo[win].winbar = keys end
    end
    show()
    -- a configuration that draws its own bars does it later
    vim.defer_fn(show, 300)
  end
end
first_change()
