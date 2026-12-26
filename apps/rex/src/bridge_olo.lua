-- Olo's skill for agents on a Rex host: one command of the Olo desktop
-- (`olo open|op|screen|forward|send|sync|notify|clipboard …`, beside this file), asked
-- through Rex and answered here as if it had run here. It is `rex do`
-- underneath, and saves an agent the three things that took a loop or
-- a guess by hand: which client is the Olo desktop (the one connected,
-- and showing this session where several are: clients the server
-- still lists as lost are passed over), a command that takes longer
-- than Rex waits (waited for), and a picture the command made (a file
-- of the desktop: fetched whole and written here, its path here put
-- in the output where the desktop's stood).
local function fail(msg, code)
  io.stderr:write("olo: " .. msg .. "\n")
  os.exit(code or 1)
end

local cmd = os.getenv("OLO_BRIDGE_CMD") or ""
local args = {}
for i = 1, tonumber(os.getenv("OLO_BRIDGE_ARGC") or "0") do
  args[i] = os.getenv("OLO_BRIDGE_ARG_" .. i) or ""
end
-- A path as the command here meant it: from where it was run.
local function here_path(p)
  if p:sub(1, 1) == "/" then return p end
  return (os.getenv("PWD") or ".") .. "/" .. p
end
-- Format structured Rex errors cleanly instead of `table: 0x...`.
local function fmt_err(why)
  if type(why) == "table" then
    if rex and rex.json and rex.json.encode then
      local ok, enc = pcall(rex.json.encode, why)
      if ok and type(enc) == "string" then return enc end
    end
    if why.message then return tostring(why.message) end
  end
  return tostring(why)
end
-- Rex's Lua 5.1 encodes an empty table as JSON `{}`, not `[]`, which fails
-- array schemas (`"args" must be array, not object`). Omit `args` when empty;
-- every Olo bridge action treats an omitted `args` field as an empty list.
local function opt_args(t)
  if #t > 0 then return t end
  return nil
end
local asked = ({
  open = function() return "olo.open", { target = args[1] or "" } end,
  op = function() return "olo.op", { args = opt_args(args) } end,
  screen = function() return "olo.screen", { args = opt_args(args) } end,
  forward = function() return "olo.forward", { args = opt_args(args) } end,
  -- (Paths as the command here meant them: whole, from where it was run.)
  send = function()
    local whole = {}
    for i, x in ipairs(args) do whole[i] = x:sub(1, 1) == "-" and x or ((x:sub(1, 1) == "/") and x or ((os.getenv("PWD") or ".") .. "/" .. x)) end
    return "olo.send", { args = opt_args(whole) }
  end,
  -- (Its folder made whole as `send`'s paths are; its words and `--exclude`
  -- patterns left as they are.)
  sync = function()
    local whole = {}
    local words = { ls = true, list = true, wait = true, stop = true, rm = true, conflicts = true }
    local skip_next = false
    for i, x in ipairs(args) do
      if skip_next then
        whole[i] = x
        skip_next = false
      elseif x == "--exclude" or x == "-x" then
        whole[i] = x
        skip_next = true
      elseif x:sub(1, 1) == "-" or (i == 1 and words[x]) or x:sub(1, 1) == "/" then
        whole[i] = x
      else
        whole[i] = (os.getenv("PWD") or ".") .. "/" .. x
      end
    end
    return "olo.sync", { args = opt_args(whole) }
  end,
  get = function() return "olo.get", { args = opt_args(args) } end,
  fetch = function() return "olo.get", { args = opt_args(args) } end,
  ls = function() return "olo.ls", { args = opt_args(args) } end,
  notify = function() return "olo.notify", { title = args[1] or "", body = args[2] or "" } end,
  clipboard = function() return "olo.clipboard.set", { text = args[1] or "" } end,
  paste = function() return "olo.clipboard.get", {} end,
  run = function() return "olo.run", { id = os.getenv("OLO_RUN_ID") or "", args = opt_args(args) } end,
  run_cancel = function() return "olo.run.cancel", { id = os.getenv("OLO_RUN_ID") or "" } end,
  agent = function()
    local sub = args[1] or ""
    local rest = {}
    local i = 2
    local passthrough = false
    while i <= #args do
      local x = args[i]
      if x == "--" then
        passthrough = true
        rest[#rest + 1] = x
      elseif not passthrough and (sub == "start" or sub == "spawn") and (x == "--prompt-file" or x:match("^%-%-prompt%-file=")) then
        local path = x:match("^%-%-prompt%-file=(.*)$")
        if not path then
          i = i + 1
          path = args[i]
        end
        if not path then fail("--prompt-file requires a file path", 2) end
        local f = io.open(here_path(path), "rb")
        if not f then fail("couldn't read prompt file " .. path, 1) end
        local body = f:read("*a") or ""
        f:close()
        rest[#rest + 1] = "--prompt"
        rest[#rest + 1] = body
      elseif not passthrough and (sub == "send" or sub == "input") and (x == "--file" or x:match("^%-%-file=")) then
        local path = x:match("^%-%-file=(.*)$")
        if not path then
          i = i + 1
          path = args[i]
        end
        if not path then fail("--file requires a file path", 2) end
        local f = io.open(here_path(path), "rb")
        if not f then fail("couldn't read send file " .. path, 1) end
        local body = f:read("*a") or ""
        f:close()
        rest[#rest + 1] = "--text"
        rest[#rest + 1] = body
        rest[#rest + 1] = "--paste"
      else
        rest[#rest + 1] = x
      end
      i = i + 1
    end
    local map = {
      start = "olo.agent.start",
      spawn = "olo.agent.start",
      list = "olo.agent.list",
      ls = "olo.agent.list",
      status = "olo.agent.status",
      read = "olo.agent.read",
      tail = "olo.agent.read",
      watch = "olo.agent.watch",
      wait = "olo.agent.watch",
      send = "olo.agent.send",
      input = "olo.agent.send",
      approve = "olo.agent.approve",
      stop = "olo.agent.stop",
      close = "olo.agent.stop",
      kill = "olo.agent.stop",
      prune = "olo.agent.prune",
      focus = "olo.agent.focus",
    }
    local act = map[sub]
    if not act then
      fail("usage: olo agent <start|list|status|read|watch|send|approve|stop|prune|focus> [ARGS…]", 2)
    end
    return act, { args = opt_args(rest), cwd = os.getenv("PWD") or "" }
  end,
})[cmd]
if not asked then
  fail("usage: olo agent <start|list|status|read|watch|send|approve|stop|prune|focus> … | olo open URL | olo get rex://local/PATH [DEST] | olo ls rex://local/PATH | olo op ARGS… | olo screen ARGS… | olo forward ARGS… | olo send PATH… | olo sync ARGS… | olo run [--cwd DIR] -- COMMAND… | olo notify TITLE [BODY] | olo clipboard TEXT | olo paste", 2)
end
local action, a = asked()

local function base64_of(path)
  local b = rex.exec({ "sh", "-c", 'base64 < "$1"', "sh", here_path(path) })
  if not (b and b.ok) then fail("couldn't read " .. path .. " to send it to the Olo desktop", 1) end
  return (b.stdout or ""):gsub("[\r\n]", "")
end
local force, mode = false, "600"
local invalid_switch
-- op's standard input (kept by `olo`) and the files its flags read are
-- this host's: sent with it, as the desktop takes nothing of its own
-- for a host (`bridge::OpCarry`).
if cmd == "op" then
  -- Match op's Args::parse. A value can look like a switch, and the
  -- last spelling of --force decides whether to replace a host file.
  local switches = { f = "force", h = "help", n = "no-newline", v = "version" }
  local names = "reveal otp force no-newline no-masking raw help version debug no-color iso-timestamps cache include-archive all favorite long dry-run archive no-warning strict"
  for name in names:gmatch("%S+") do switches[name] = name end
  local reads = { i = true, ["in-file"] = true, template = true, ["env-file"] = true }
  local paths, i = {}, 1
  while i <= #args and args[i] ~= "--" do
    local flag = args[i]:match("^%-%-?(.+)$")
    if flag then
      local name, value = flag:match("^([^=]*)=(.*)$")
      name = name or flag
      local switch = switches[name]
      if switch then
        local setting = (value or "true"):lower()
        local archive = switch == "include-archive" and (setting == "0" or setting == "1" or setting == "yes" or setting == "no")
        if setting ~= "true" and setting ~= "false" and not archive then
          invalid_switch = switch
          break
        end
        if switch == "force" then force = setting == "true" end
      elseif name ~= "generate-password" and name ~= "ssh-generate-key" then
        if not value then
          i = i + 1
          value = args[i]
        end
        if value and reads[name] then paths[#paths + 1] = value end
        if name == "file-mode" then mode = (value or ""):gsub("^0o", "") end
      end
    end
    i = i + 1
  end
  -- Older copies of olo leave a named input file for Lua to remove,
  -- even when a bad switch means we won't read it.
  local stdin = os.getenv("OLO_BRIDGE_STDIN")
  if stdin and stdin ~= "" then
    if not invalid_switch then a.stdin = base64_of(stdin) end
    if os.getenv("OLO_BRIDGE_STDIN_KEPT") ~= "1" then os.remove(stdin) end
  end
  if not invalid_switch and #paths > 0 then
    a.files = {}
    for _, path in ipairs(paths) do a.files[path] = base64_of(path) end
  end
elseif cmd == "screen" or cmd == "get" or cmd == "fetch" or cmd == "agent" then
  force, mode = true, "644"
end

local session, block = os.getenv("REX_SESSION"), os.getenv("REX_BLOCK")
local list, err = rex.call("client.list", {})
-- (69: the desktop couldn't be asked, here or for this. The desktop
-- commands beside this go on to the host's own then.)
if not list then fail("the Rex server here didn't answer: " .. fmt_err(err), 69) end
local app, shown
for _, c in ipairs(list.clients or {}) do
  if c.connection_state == "connected" and c.info and c.info.kind == "app" and c.info.name == "Olo Rex" then
    app = app or c.client_id
    for _, s in ipairs(c.session_ids or {}) do
      if s == session then shown = c.client_id end
    end
  end
end
app = shown or app
if not app then fail("no Olo desktop is connected to this Rex server now (open this host in Olo's Rex)", 69) end

-- With no desktop, the host's op gets the original pipe. Otherwise
-- reject bad switches here. The shell left stdin alone, and an older
-- desktop could accept the switch and overwrite a file with empty input.
if invalid_switch then fail("--" .. invalid_switch .. " needs true or false") end

-- (69 says the desktop wasn't asked, and the caller may do it here
-- instead. Once the desktop has answered at all it has the request: an
-- answer lost after that says nothing of whether it was done, and a
-- caller that went on to do it here could do it twice (a vault item
-- made on the desktop and again by the host's own `op`). 75 then: not
-- known, try again.)
-- (`op` is 75 from its first asking: it may change a vault, and an
-- error from the asking itself doesn't say whether the desktop got it.
-- The other commands' first asking stays 69: a link opened twice is
-- better than one not opened.)
local asked_once = false
local function ask(name, with, on_loss)
  local r, why = rex.call("client.perform", { client_id = app, action = name, args = with, session_id = session, block_id = block, timeout_ms = 30000 })
  if not r then
    if on_loss then on_loss() end
    if asked_once or cmd == "op" then fail("the Olo desktop was asked and its answer was lost (" .. fmt_err(why) .. "): whether it was done isn't known; nothing more was done here", 75) end
    fail(fmt_err(why), 69)
  end
  asked_once = true
  return r.result or {}
end

local r = ask(action, a)
if cmd == "run_cancel" then
  os.exit(0)
end
if cmd == "run" then
  local function flush_chunk(chunk)
    if chunk.stdout and chunk.stdout ~= "" then
      io.write(chunk.stdout)
      io.stdout:flush()
    end
    if chunk.stderr and chunk.stderr ~= "" then
      io.stderr:write(chunk.stderr)
      io.stderr:flush()
    end
  end
  flush_chunk(r)
  while not r.done and r.id and r.id ~= "" do
    r = ask("olo.run.poll", { id = r.id })
    flush_chunk(r)
  end
  local code = type(r.data) == "table" and tonumber(r.data.code) or nil
  os.exit(r.ok and 0 or ((code and code ~= 0) and code or 1))
end
while r.pending do r = ask("olo.wait", { id = r.pending }) end

-- Ask for one piece at a time. Decoding a 600 kB piece byte by byte
-- exhausted the stack in Rex's Lua.
local function transfer(f, part, draft, discard)
  local offset = 0
  repeat
    local piece = ask("olo.file", { id = f.id, offset = offset }, discard)
    if not piece.ok or type(piece.base64) ~= "string" or type(piece.done) ~= "boolean" or type(piece.count) ~= "number"
        or piece.count < 0 or (piece.count == 0 and not piece.done) then
      return nil, "the desktop didn't send the whole file"
    end
    local b64, err = io.open(part, "wb")
    if not b64 then return nil, err end
    local wrote, why = b64:write(piece.base64)
    local closed, close_err = b64:close()
    if not wrote or not closed then return nil, why or close_err end
    local decoded = rex.exec({ "sh", "-c", 'umask 077 && base64 -d < "$1" >> "$2"', "sh", part, draft })
    if not (decoded and decoded.ok) then return nil, "base64 couldn't decode the file" end
    offset = offset + piece.count
  until piece.done
  local file, err = io.open(draft, "rb")
  if not file then return nil, err end
  local size = file:seek("end")
  file:close()
  if size ~= offset or (f.size and size ~= f.size) then return nil, "the file arrived incomplete" end
  return true
end

-- Without --force an existing file must be empty. Never open it for
-- reading here. It could be a pipe, or a file we can't read.
local function destination(path)
  local check = rex.exec({ "sh", "-c", [[
    if [ -L "$1" ]; then exit 1
    elif [ ! -e "$1" ]; then echo new
    elif [ -f "$1" ] && [ ! -s "$1" ]; then echo empty
    else exit 1
    fi]], "sh", path })
  if check and check.ok then return (check.stdout or ""):match("^%w+") end
end

local function publish(f, draft, here, target)
  if f.to then
    local changed = rex.exec({ "chmod", mode, draft })
    if not (changed and changed.ok) then return nil, "couldn't set the file mode" end
    -- Claim a free name in one step. Recheck an empty file in case
    -- another command wrote to it while we fetched the contents.
    if target == "new" then
      local linked = rex.exec({ "link", draft, here })
      if linked and linked.ok then return true end
      return nil, "couldn't create the file without replacing another one"
    elseif target == "empty" and destination(here) ~= "empty" then
      return nil, "the file changed during the transfer"
    end
  end
  return os.rename(draft, here)
end

local function save(f, here)
  -- Keep both the encoded piece and the draft private. A draft beside
  -- its destination can be renamed even if the bridge runs on tmpfs.
  local parent = here:match("^(.*/)[^/]+$")
  if not parent then return nil, "missing file name" end
  local target
  if f.to then
    if not mode:match("^0*[0-7]?[0-7]?[0-7]$") then return nil, "invalid file mode" end
    if not force then
      target = destination(here)
      if target ~= "new" and target ~= "empty" then return nil, "file exists, use --force to replace it" end
    end
  end
  local made = rex.exec({ "sh", "-c", 'umask 077 && mkdir -p "$1" && mktemp -d "$1.olo-XXXXXXXX"', "sh", parent })
  if not (made and made.ok and made.stdout and made.stdout ~= "") then return nil, "couldn't create a temporary folder" end
  local folder = made.stdout:gsub("\n$", "")
  local part, draft = folder .. "/piece", folder .. "/file"
  local function discard()
    os.remove(part)
    os.remove(draft)
    os.remove(folder)
  end
  local ok, err = transfer(f, part, draft, discard)
  if ok then ok, err = publish(f, draft, here, target) end
  discard()
  return ok, err
end

local out = r.stdout or ""
local dir = os.getenv("OLO_BRIDGE_DIR") or "/var/tmp/olo-rex-bridge"
local failed = false
local function report(path, why)
  failed = true
  io.stderr:write("olo: couldn't write " .. path .. " (" .. (why or "write failed") .. ")\n")
end
-- Print binary output after the text, once the paths in it are local.
local printed = {}
for _, f in ipairs(r.files or {}) do
  local name = (f.path:match("([^/]+)$") or "picture.png"):gsub("[^%w%._-]", "_")
  local here = f.to and here_path(f.to) or dir .. "/" .. name
  if f.to and (cmd == "get" or cmd == "fetch") then
    local is_dir = rex.exec({ "sh", "-c", '[ -d "$1" ]', "sh", here })
    if is_dir and is_dir.ok then
      here = here:gsub("/+$", "") .. "/" .. name
    end
  end
  if f.stdout then here = dir .. "/stdout." .. f.id end
  local ok, err = save(f, here)
  if not ok then
    report(f.to or here, err)
  elseif f.stdout then
    printed[#printed + 1] = here
  elseif not (cmd == "agent" and (f.path == here or out:sub(1, 1) == "{")) then
    -- The hub already resolved the paths in an agent's JSON answer.
    local at, to = out:find(f.path, 1, true)
    while at do
      out = out:sub(1, at - 1) .. here .. out:sub(to + 1)
      at, to = out:find(f.path, at + #here, true)
    end
  end
end
if not io.write(out) then report("standard output") end
for _, p in ipairs(printed) do
  local file, err = io.open(p, "rb")
  if file then
    local bytes, why = file:read("*a")
    file:close()
    if not bytes or not io.write(bytes) then report("standard output", why) end
  else
    report("standard output", err)
  end
  os.remove(p)
end
if not io.stdout:flush() then report("standard output") end
io.stderr:write(r.stderr or "")
local code = type(r.data) == "table" and tonumber(r.data.code) or nil
if not r.ok then os.exit((code and code ~= 0) and code or 1) end
os.exit(failed and 1 or 0)
