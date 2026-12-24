-- The view of `miso diff`: nvim's own directory diff, and a few keys to go through the files.
-- MISO_DIFF_LEFT and MISO_DIFF_RIGHT are the two folders to compare.
vim.cmd.packadd("nvim.difftool")

local keys = " Tab next file · Shift-Tab previous · Enter open · ]c [c change · q quit"

-- goes to the first change of the file, once its two sides are there
local function first_change(tries)
  local entry = vim.fn.getqflist({ idx = 0, items = 1 })
  local pair = entry.items[entry.idx] and entry.items[entry.idx].user_data
  local shown = {}
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    if vim.wo[win].diff then shown[vim.fn.resolve(vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(win)))] = win end
  end
  local win = pair and shown[pair.left] and shown[pair.right]
  if win then
    vim.api.nvim_win_call(win, function() vim.cmd("normal! gg") end)
    vim.api.nvim_set_current_win(win)
    if vim.fn.diff_hlID(1, 1) == 0 then pcall(vim.cmd, "silent! normal! ]czz") end
  elseif (tries or 0) < 40 then
    vim.defer_fn(function() first_change((tries or 0) + 1) end, 25)
  end
end

-- the next or the previous file of the list, around its ends
local function go(step)
  local list = vim.fn.getqflist({ idx = 0, size = 0 })
  if list.size > 1 then
    vim.cmd.cc((list.idx - 1 + step) % list.size + 1)
    vim.schedule(first_change)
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

-- The colours of a review: a light red or green under the code, whose own colours stay, a stronger
-- one under the words that changed, and - or + beside the numbers.
local RED, GREEN = 0xf85149, 0x2ea043

local function colours()
  local dark = vim.o.background == "dark"
  -- (no background when the terminal is seen through)
  local base = vim.api.nvim_get_hl(0, { name = "Normal", link = false }).bg or (dark and 0x1d2021 or 0xffffff)
  local function mix(colour, part)
    local out = 0
    for _, shift in ipairs({ 16, 8, 0 }) do
      local from, to = bit.band(bit.rshift(base, shift), 255), bit.band(bit.rshift(colour, shift), 255)
      out = out * 256 + math.floor(from + (to - from) * part + 0.5)
    end
    return out
  end
  for name, colour in pairs({ Old = RED, New = GREEN }) do
    vim.api.nvim_set_hl(0, "MisoDiff" .. name, { bg = mix(colour, 0.13) })
    vim.api.nvim_set_hl(0, "MisoDiff" .. name .. "Word", { bg = mix(colour, 0.34) })
    vim.api.nvim_set_hl(0, "MisoDiff" .. name .. "Sign", { fg = colour, bg = mix(colour, 0.13), bold = true })
  end
  vim.api.nvim_set_hl(0, "MisoDiffPlus", { fg = GREEN })
  vim.api.nvim_set_hl(0, "MisoDiffMinus", { fg = RED })
  vim.api.nvim_set_hl(0, "MisoDiffNone", { bg = mix(dark and 0xffffff or 0, 0.04) })
end
colours()
vim.api.nvim_create_autocmd("ColorScheme", { callback = colours })
vim.opt.diffopt:append("inline:word")
vim.opt.fillchars:append({ diff = " " })

local old_root = vim.fn.resolve(vim.env.MISO_DIFF_LEFT) .. "/"

-- nvim 0.13 gives the margin of the line below an empty area the number of the line above, on its
-- last empty row and on its own: the line being drawn tells the two apart.
local drawn = { line = 0, rows = 0 }
vim.api.nvim_set_decoration_provider(vim.api.nvim_create_namespace("miso.diff.margin"), {
  on_win = function(_, win) return vim.wo[win].diff end,
  on_line = function(_, _, _, row) drawn = { line = row + 1, rows = 0 } end,
})

-- the margin of a line: its number, then its sign
function _G.MisoDiffMargin()
  local line, part = vim.v.lnum, vim.v.virtnum
  if part == 0 and line == drawn.line - 1 then
    drawn.rows = drawn.rows + 1
    line, part = drawn.line, drawn.rows == 1 and -1 or 0
  end
  local number = part == 0 and tostring(line) or ""
  if part < 0 or vim.fn.diff_hlID(line, 1) == 0 then return "%=" .. number .. "   " end
  local old = vim.startswith(vim.fn.resolve(vim.api.nvim_buf_get_name(0)), old_root)
  return ("%%=%s %%#MisoDiff%sSign#%s "):format(number, old and "Old" or "New", part == 0 and (old and "-" or "+") or " ")
end

local function style()
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    if vim.wo[win].diff then
      local name = vim.fn.resolve(vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(win)))
      local side = "MisoDiff" .. (vim.startswith(name, old_root) and "Old" or "New")
      local function set(option, value)
        if vim.wo[win][option] ~= value then vim.api.nvim_set_option_value(option, value, { win = win, scope = "local" }) end
      end
      set("winhighlight", ("DiffAdd:%s,DiffChange:%s,DiffText:%sWord,DiffTextAdd:%sWord,DiffDelete:MisoDiffNone"):format(side, side, side, side))
      set("number", true)
      -- what was committed is there to be read
      if side == "MisoDiffOld" then vim.bo[vim.api.nvim_win_get_buf(win)].modifiable = false end
      -- on both sides: a bar on one only would shift its lines
      set("winbar", side == "MisoDiffOld" and " %#MisoDiffMinus#-%* before" or " %#MisoDiffPlus#+%* after")
      set("statuscolumn", "%{%v:lua.MisoDiffMargin()%}")
    end
  end
end
vim.api.nvim_create_autocmd({ "DiffUpdated", "BufWinEnter" }, {
  -- (a configuration sets its own margin when a file is shown)
  callback = function()
    vim.schedule(style)
    vim.defer_fn(style, 80)
  end,
})

vim.api.nvim_create_autocmd("OptionSet", { pattern = "winbar", callback = function() vim.schedule(style) end })

-- how many lines each file of the list gained and lost, after its name
local function counts(buf)
  local function text(path)
    local file = io.open(path, "rb")
    local data = file and file:read("*a") or ""
    if file then file:close() end
    return data
  end
  local ns = vim.api.nvim_create_namespace("miso.diff.counts")
  for i, item in ipairs(vim.fn.getqflist()) do
    local pair = item.user_data
    local old, new = text(pair.left), text(pair.right)
    local label = { { "  binary", "Comment" } }
    if not (old:find("\0", 1, true) or new:find("\0", 1, true)) then
      local plus, minus = 0, 0
      for _, hunk in ipairs(vim.text.diff(old, new, { result_type = "indices" })) do
        minus, plus = minus + hunk[2], plus + hunk[4]
      end
      label = { { "  +" .. plus, "MisoDiffPlus" }, { " -" .. minus, "MisoDiffMinus" } }
    end
    vim.api.nvim_buf_set_extmark(buf, ns, i - 1, 0, { virt_text = label })
  end
end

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
    counts(vim.api.nvim_win_get_buf(win))
    -- a configuration that draws its own bars does it later
    vim.defer_fn(show, 300)
  end
end
first_change()
vim.schedule(style)
