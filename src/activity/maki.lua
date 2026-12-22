-- Records Maki tool calls with saw-my-agent. It observes only: nothing here
-- can change or fail a call, and tool output is never sent.
--
-- 1. Save this file as lua/saw_my_agent.lua in the folder for its scope:
--      @FOLDER@
-- 2. Add this line to init.lua in the same folder:
--      require("saw_my_agent")
-- 3. plugin.toml in the same folder must grant, under [permissions]:
--      run, fs_read, fs_write, session_read
-- 4. Run /reload in Maki.

-- true: every repository, without tool inputs. false: only the repository Maki
-- was started in, with inputs.
local GLOBAL = false

-- Bytes sent in one go; a single event may be larger.
local MAX_BATCH = 2 * 1024 * 1024

local home = maki.fs.root(maki.uv.cwd(), ".git")
local lock = maki.async.semaphore(1) -- one process at a time keeps the order
local sending = false -- a background task is emptying the queue
local queue = {} -- events not sent yet, oldest first
local last_ms = 0
local logs = {} -- where each session is being recorded
local running = {} -- per session: calls without a result yet, by id
local instance = tostring(maki.uv.gettimeofday())
local count = 0

local function now()
  local sec, usec = maki.uv.gettimeofday()
  return sec * 1000 + usec // 1000
end

-- Where a session works now, or nil when it is not to be recorded.
local function place(id)
  local session = maki.session.read({ session = id })
  local cwd = session and session.cwd
  local root = cwd and maki.fs.root(cwd, ".git")
  if root and (GLOBAL or root == home) then
    return { cwd = cwd, root = root }
  end
end

local function add(event, at, ms)
  last_ms = math.max(last_ms, ms) -- callbacks may get here out of order
  event.ts_ms = last_ms
  event.cwd = at.cwd
  table.insert(queue, { id = event.session_id, root = at.root, line = maki.json.encode(event) })
end

local function finish(id)
  if logs[id] then
    add({ hook_event_name = "SessionEnd", session_id = id }, logs[id], now())
    logs[id] = nil
  end
end

-- Hands `lines` to one saw-my-agent process.
local function run(id, root, lines, timeout_ms)
  local dir = maki.session.data_dir({ session = id })
  if not dir then
    return
  end
  dir = maki.fs.joinpath(dir, "saw-my-agent")
  -- Left over from a Maki that was killed while recording.
  maki.fs.rm(dir, { recursive = true, force = true })
  maki.fs.mkdir(dir, { parents = true })
  count = count + 1
  -- Jobs have no stdin, so the events travel in a short-lived file.
  local file = maki.fs.joinpath(dir, instance .. "-" .. count .. ".jsonl")
  if not maki.fs.write(file, table.concat(lines, "\n")) then
    return
  end
  local command = { "saw-my-agent", "hook", "--maki", "--payload-file", file }
  if GLOBAL then
    table.insert(command, "--global")
  end
  local job, err = maki.fn.jobstart(command, { cwd = root, stdout = false, stderr = false })
  if job then
    maki.fn.jobwait(job, timeout_ms)
  else
    maki.log.warn("saw-my-agent did not start: " .. tostring(err))
  end
  maki.fs.rm(file, { force = true })
end

-- Sends everything that waits. Events that arrive while a process runs go out
-- together with the next one.
local function flush(timeout_ms)
  local permit = lock:acquire()
  local ok, err = pcall(function()
    while #queue > 0 do
      local first, lines, bytes = queue[1], {}, 0
      repeat
        local item = table.remove(queue, 1)
        table.insert(lines, item.line)
        bytes = bytes + #item.line
        local following = queue[1]
      until not following or following.root ~= first.root or bytes + #following.line > MAX_BATCH
      run(first.id, first.root, lines, timeout_ms)
    end
  end)
  permit:release()
  if not ok then
    maki.log.warn("saw-my-agent: " .. tostring(err))
  end
end

local function send(name, data, at, ms)
  if not at then
    return
  end
  local id = data.session_id
  if not logs[id] or logs[id].root ~= at.root then
    finish(id) -- /cd moved the session to another repository
    add({ hook_event_name = "SessionStart", session_id = id }, at, ms)
    logs[id] = at
  end
  add({
    hook_event_name = name,
    session_id = id,
    tool_name = data.tool,
    tool_use_id = data.tool_id,
    tool_input = not GLOBAL and data.input or nil,
    duration_ms = data.duration_ms,
    is_interrupt = data.interrupted,
  }, at, ms)
  -- Maki waits for this callback before it delivers the next event, so sending
  -- here would put a burst of calls seconds behind and lose it at shutdown.
  if not sending then
    sending = true
    maki.async.spawn(function()
      flush(5000)
      sending = false
    end)
  end
end

maki.api.create_autocmd("ToolStart", {
  callback = function(ev)
    local data, ms = ev.data, now()
    data.at = place(data.session_id)
    running[data.session_id] = running[data.session_id] or {}
    running[data.session_id][data.tool_id] = data
    send("PreToolUse", data, data.at, ms)
  end,
})

maki.api.create_autocmd("ToolDone", {
  callback = function(ev)
    local data, ms = ev.data, now()
    local calls = running[data.session_id] or {}
    local start = calls[data.tool_id]
    calls[data.tool_id] = nil
    -- Without a duration the call never ran.
    data.interrupted = data.is_error and not data.duration_ms
    local name = data.is_error and "PostToolUseFailure" or "PostToolUse"
    -- The result belongs where the call started, even after /cd.
    send(name, data, start and start.at or place(data.session_id), ms)
  end,
})

-- A call stopped with Esc gets no ToolDone and would look like it still runs.
-- An idle session runs nothing, so whatever is left was interrupted.
maki.api.create_autocmd("SessionStatusChanged", {
  callback = function(ev)
    if ev.data.status ~= "idle" then
      return
    end
    local calls = running[ev.data.session_id] or {}
    running[ev.data.session_id] = nil
    for _, data in pairs(calls) do
      data.interrupted = true
      send("PostToolUseFailure", data, data.at, now())
    end
  end,
})

maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    local id = ev.data.session_id
    running[id] = nil
    -- After a reload the session goes on: only send what waits.
    if ev.data.reason ~= "reload" then
      finish(id)
    end
    -- Maki allows about two seconds while it shuts down.
    flush(1500)
  end,
})
