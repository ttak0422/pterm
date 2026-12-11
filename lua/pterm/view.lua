-- Reading positions are UI state, independent of the application's PTY cursor.
local M = {}

local context_radius = 3

local function snapshot(win, buf)
	local view = vim.api.nvim_win_call(win, vim.fn.winsaveview)
	local row = view.lnum
	local first = math.max(0, row - context_radius - 1)
	local last = math.min(vim.api.nvim_buf_line_count(buf), row + context_radius)
	local lines = vim.api.nvim_buf_get_lines(buf, first, last, false)
	local index = row - first
	return { view = view, lines = lines, index = index }
end

local function locate(lines, anchor)
	local context, index = anchor.lines, anchor.index
	local center, before, after = context[index], context[index - 1], context[index + 1]
	local found, ambiguous, same_row
	local center_row, center_count = nil, 0
	for row, line in ipairs(lines) do
		if line == center then
			center_row = row
			center_count = center_count + 1
			if (not before or lines[row - 1] == before) and (not after or lines[row + 1] == after) then
				ambiguous = ambiguous or found ~= nil
				found = row
				if row == anchor.view.lnum then
					same_row = row
				end
			end
		end
	end
	-- With repeated output, keep the previous viewport when its original
	-- row still matches. Do not jump to a different, indistinguishable row.
	if ambiguous then
		return same_row
	end
	if found then
		return found
	end
	if center_count ~= 1 or not center:find("%S") then
		return nil
	end

	-- Resize/replay may rewrap a neighboring row without changing the row
	-- being read. Recover only when two distinct, nonblank, unique lines
	-- still agree on the local neighborhood and order.
	local witnesses = {}
	for i, line in ipairs(context) do
		if line ~= center and line:find("%S") then
			if witnesses[line] then
				witnesses[line].duplicate = true
			else
				witnesses[line] = { before = i < index, count = 0 }
			end
		end
	end
	for row, line in ipairs(lines) do
		local witness = witnesses[line]
		if witness then
			witness.count = witness.count + 1
			witness.row = row
		end
	end
	for _, witness in pairs(witnesses) do
		if
			not witness.duplicate
			and witness.count == 1
			and (witness.row < center_row) == witness.before
			and math.abs(witness.row - center_row) <= 2 * context_radius
		then
			return center_row
		end
	end
end

local function locate_in_buffer(buf, anchor)
	local first = anchor.view.lnum - anchor.index
	local last = first + #anchor.lines
	if
		last <= vim.api.nvim_buf_line_count(buf)
		and vim.deep_equal(anchor.lines, vim.api.nvim_buf_get_lines(buf, first, last, false))
	then
		return anchor.view.lnum
	end
	return locate(vim.api.nvim_buf_get_lines(buf, 0, -1, false), anchor)
end

local function apply(win, anchor, row)
	local view = vim.deepcopy(anchor.view)
	view.topline = math.max(1, view.topline + row - view.lnum)
	view.lnum = row
	vim.api.nvim_win_call(win, function()
		vim.fn.winrestview(view)
	end)
end

function M.new(buf)
	local state = { buf = buf, pending = nil, replay = 0 }
	local away = {}

	function state:leave_tab()
		local win = vim.api.nvim_get_current_win()
		if
			vim.api.nvim_get_mode().mode:sub(1, 1) == "t"
			or vim.fn.getwininfo(win)[1].botline >= vim.api.nvim_buf_line_count(buf)
		then
			away[win] = nil
			return
		end
		away[win] = (self.pending and self.pending[win]) or snapshot(win, buf)
	end

	function state:enter_tab()
		local win = vim.api.nvim_get_current_win()
		local anchor = away[win]
		if not anchor then
			return
		end
		-- Neovim may center the cursor as it finishes switching tabs. Replay
		-- might also have moved history while this window was hidden.
		vim.schedule(function()
			if away[win] ~= anchor or vim.api.nvim_get_current_win() ~= win then
				return
			end
			away[win] = nil
			if vim.api.nvim_win_get_buf(win) ~= buf or vim.api.nvim_get_mode().mode:sub(1, 1) == "t" then
				return
			end
			local row = locate_in_buffer(buf, anchor)
			if row then
				apply(win, anchor, row)
			end
		end)
	end

	function state:forget_window(win)
		away[win] = nil
	end
	function state:save()
		self.replay = self.replay + 1
		self.ready = false
		-- A newer reset supersedes an in-flight replay, but must not replace
		-- the original anchors with the temporarily cleared native buffer.
		if self.pending then
			return
		end
		local saved = {}
		local current = vim.api.nvim_get_current_win()
		local input = vim.api.nvim_get_mode().mode:sub(1, 1) == "t"
		for _, win in ipairs(vim.api.nvim_list_wins()) do
			if vim.api.nvim_win_get_buf(win) == self.buf and not (win == current and input) then
				saved[win] = away[win] or snapshot(win, self.buf)
			end
		end
		self.pending = saved
		-- A timeout only abandons stale anchors; it never moves a cursor.
		vim.defer_fn(function()
			if self.pending == saved then
				self.pending = nil
			end
		end, 30000)
	end
	function state:cancel()
		away[vim.api.nvim_get_current_win()] = nil
		if self.pending then
			self.pending[vim.api.nvim_get_current_win()] = nil
			if next(self.pending) == nil then
				self.pending = nil
			end
		end
	end
	function state:restore(from_update)
		self.ready = true
		local saved = self.pending
		local replay = self.replay
		if not saved then
			return
		end
		vim.schedule(function()
			-- A following resize can start before this callback runs. Both
			-- replays share the anchor, but only the latest may consume it.
			if self.replay ~= replay or self.pending ~= saved or not vim.api.nvim_buf_is_valid(self.buf) then
				return
			end
			local lines = vim.api.nvim_buf_get_lines(self.buf, 0, -1, false)
			for win, anchor in pairs(saved) do
				if
					vim.api.nvim_win_is_valid(win)
					and vim.api.nvim_win_get_buf(win) == self.buf
					and not (win == vim.api.nvim_get_current_win() and vim.api.nvim_get_mode().mode:sub(1, 1) == "t")
				then
					local found = locate(lines, anchor)
					if found then
						apply(win, anchor, found)
						saved[win] = nil
					elseif from_update then
						-- The completed native refresh has no unique anchor. Do not
						-- reconsider it against unrelated future application output.
						saved[win] = nil
					end
				else
					saved[win] = nil
				end
			end
			if next(saved) == nil then
				self.pending = nil
			end
		end)
	end
	-- TermRequest can precede Neovim's throttled native-buffer refresh.
	-- Retry from the actual buffer update, not an assumed rendering delay.
	vim.api.nvim_buf_attach(buf, false, {
		on_lines = function()
			if state.pending and state.ready then
				state:restore(true)
			end
		end,
	})
	return state
end
return M
