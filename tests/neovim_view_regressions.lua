-- View-state and native terminal replay regressions; no external PTY or daemon required.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
local views = require("pterm.view")
local buf = vim.api.nvim_create_buf(false, true)
vim.api.nvim_set_current_buf(buf)
local win = vim.api.nvim_get_current_win()
local previous
local function fixture()
	vim.api.nvim_set_current_buf(buf)
	if previous then
		previous.pending = nil
	end
	local lines = {}
	for i = 1, 60 do
		lines[i] = ("record-%02d"):format(i)
	end
	vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
	vim.cmd("normal! 20Gzt")
	vim.api.nvim_win_set_cursor(win, { 20, 3 })
	local state = views.new(buf)
	previous = state
	state:save()
	return state, lines
end
local function settle(state)
	state:restore()
	vim.wait(20)
end
local state, lines = fixture()
vim.api.nvim_buf_set_lines(buf, 0, 0, false, { "new-first" })
vim.api.nvim_win_set_cursor(win, { 1, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 21 and vim.fn.winsaveview().col == 3, "unique shifted anchor was not restored")

state, lines = fixture()
vim.list_extend(lines, { "record-19", "record-20", "record-21" })
vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
vim.api.nvim_win_set_cursor(win, { 1, 0 })
settle(state)
assert(
	vim.fn.winsaveview().lnum == 20 and vim.fn.winsaveview().col == 3,
	"duplicate anchor at the original row should keep the saved view"
)

state, lines = fixture()
table.insert(lines, 1, "new-first")
vim.list_extend(lines, { "record-19", "record-20", "record-21" })
vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
vim.api.nvim_win_set_cursor(win, { 1, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 1, "ambiguous shifted anchors must not be guessed")

state = fixture()
vim.api.nvim_buf_set_lines(buf, 18, 21, false, { "reflowed", "or truncated" })
vim.api.nvim_win_set_cursor(win, { 1, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 1, "missing anchor must not restore a stale row number")

state = fixture()
state:cancel()
vim.api.nvim_win_set_cursor(win, { 8, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 8, "user input must cancel pending restoration")

state = fixture()
state:save() -- a superseding reset must keep the original anchor
vim.api.nvim_win_set_cursor(win, { 1, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 20, "repeated reset replaced the original anchor")

state = fixture()
-- A tab switch can queue a second resize before the first scheduled
-- restoration runs. The native cursor moves to the tail on each reset.
state:restore()
state:save()
vim.wait(20)
vim.api.nvim_win_set_cursor(win, { 60, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 20, "an earlier replay consumed the next resize's reading position")

state = fixture()
vim.api.nvim_set_current_buf(vim.api.nvim_create_buf(false, true))
settle(state)
assert(vim.fn.winsaveview().lnum == 1, "restoration touched an unrelated buffer")
state, lines = fixture()
vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "" })
state:restore() -- completion can precede the native buffer refresh
vim.wait(20)
vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
vim.wait(20)
assert(vim.fn.winsaveview().lnum == 20, "delayed native refresh lost the anchor")

state, lines = fixture()
-- A matching line by itself is not enough after its neighborhood vanishes.
for i = 17, 23 do
	lines[i] = "different-" .. i
end
lines[50] = "record-20"
vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
vim.api.nvim_win_set_cursor(win, { 1, 0 })
settle(state)
assert(vim.fn.winsaveview().lnum == 1, "an uncorroborated anchor must not move the view")

-- Use Neovim's native terminal and the save/ready sequence from the managed
-- bridge, with replay data normalized differently after a tab switch.
local tab = vim.api.nvim_get_current_tabpage()
local terminal_buf = vim.api.nvim_create_buf(false, true)
vim.api.nvim_set_current_buf(terminal_buf)
local channel = vim.api.nvim_open_term(terminal_buf, {})
local reading = views.new(terminal_buf)
local function replay(continuation)
	local output = {}
	for i = 1, 170 do
		output[#output + 1] = ("record-%03d"):format(i)
		if i % 2 == 0 then
			output[#output + 1] = continuation
		end
	end
	return table.concat(output, "\r\n") .. "\r\n"
end
vim.api.nvim_create_autocmd("TermRequest", {
	buffer = terminal_buf,
	callback = function(event)
		if event.data.sequence == "\27]51;pterm-save-view" then
			reading:save()
		elseif event.data.sequence == "\27]51;pterm-view-ready" then
			reading:restore()
		end
	end,
})
local needle = "record-070"
local function terminal_row()
	local output = vim.api.nvim_buf_get_lines(terminal_buf, 0, -1, false)
	for row, line in ipairs(output) do
		if line == needle then
			return row
		end
	end
end
vim.api.nvim_chan_send(channel, replay("old continuation"))
assert(
	vim.wait(1000, function()
		return terminal_row() ~= nil
	end),
	"native terminal did not receive initial history"
)
vim.cmd("normal! " .. terminal_row() .. "Gzt")
vim.cmd("tabnew")
vim.api.nvim_set_current_tabpage(tab)
vim.api.nvim_chan_send(channel, "\27]51;pterm-save-view\7")
assert(
	vim.wait(1000, function()
		return reading.pending ~= nil
	end),
	"native terminal did not save its view"
)
local saved_view = reading.pending[win].view
local scrollback = vim.bo[terminal_buf].scrollback
vim.bo[terminal_buf].scrollback = 1
vim.bo[terminal_buf].scrollback = -1
vim.bo[terminal_buf].scrollback = scrollback
vim.api.nvim_chan_send(channel, "\27[2J\27[H\27[3J" .. replay("new continuation") .. "\27]51;pterm-view-ready\7")
assert(
	vim.wait(1000, function()
		return reading.ready
			and vim.tbl_contains(vim.api.nvim_buf_get_lines(terminal_buf, 0, -1, false), "new continuation")
	end),
	"native terminal replay did not finish"
)
vim.wait(100, function()
	return vim.fn.winsaveview().lnum == terminal_row()
end)
local restored = vim.fn.winsaveview()
assert(
	restored.lnum == terminal_row() and restored.lnum - restored.topline == saved_view.lnum - saved_view.topline,
	"tab return lost the terminal reading position"
)

print("Neovim view regressions passed")
vim.cmd("qa!")
