-- `fyde.helpers`: the generic helpers every scraper script used to inline in its own copy of
-- the "shared block" (the sandbox has no `require`). Loaded once per run by `host::install`,
-- after the rest of the `fyde` table, so these functions reach `fyde.http`/`fyde.html`/
-- `fyde.browser`/... through the `fyde` global at call time. A script aliases what it uses:
--
--   local helpers = fyde.helpers
--   local fail = helpers.fail
--
-- Login error contract: a rejected username/password always fails the run with exactly
-- `INVALID_CREDENTIALS`, and a rejected, expired or unanswered OTP/MFA step with exactly
-- `MFA_FAILED` (both raised with `error(code, 0)`, so the message carries no position prefix).
-- Any other failure is a free-form error message.
--
-- Log markers (grepped by fyde-scripts' tests/login_smoke.sh): `LOGIN_PAGE_FOUND` once the
-- login form has been seen, `ALREADY_LOGGED_IN` when a restored session made the login step
-- unnecessary.

-- ---------------------------------------------------------------------------------------------
-- Errors, strings and user input
-- ---------------------------------------------------------------------------------------------
local INVALID_CREDENTIALS = "INVALID_CREDENTIALS"
local MFA_FAILED = "MFA_FAILED"

local function fail(code, detail)
  if detail then
    fyde.log.warn(code .. ": " .. detail)
  end
  error(code, 0)
end

local function contains(haystack, needle)
  return (haystack or ""):lower():find(needle:lower(), 1, true) ~= nil
end

local function contains_any(haystack, needles)
  for _, needle in ipairs(needles) do
    if contains(haystack, needle) then
      return true
    end
  end
  return false
end

local function trim(s)
  return ((s or ""):gsub("^%s+", ""):gsub("%s+$", ""))
end

local function sanitize(name)
  name = trim((name or ""):gsub("%s+", " "))
  name = name:gsub('[<>:"/\\|%?%*]', "_"):gsub("%c", "")
  if name == "" then
    name = "document"
  end
  return name
end

-- French month names (and their usual abbreviations) to their number, for `iso_date`.
local FRENCH_MONTHS = {
  janvier = 1, janv = 1, ["février"] = 2, fevrier = 2, ["févr"] = 2, fevr = 2, mars = 3,
  avril = 4, avr = 4, mai = 5, juin = 6, juillet = 7, juil = 7, ["août"] = 8, aout = 8,
  septembre = 9, sept = 9, octobre = 10, oct = 10, novembre = 11, nov = 11,
  ["décembre"] = 12, decembre = 12, ["déc"] = 12, dec = 12,
}

-- The ISO `YYYY-MM-DD` form of the calendar date `text` starts with (`2025-01-31`, or a
-- timestamp like `2025-01-31T10:00:00Z`) or is written as day first (`31/01/2025`,
-- `31.01.2025`, `31-01-2025`, `1/2/2025`, or in French words: `31 janvier 2025`, `1er févr.
-- 2025`), else nil: also for a day that doesn't exist. What `fyde.save_document`'s `issued_on`
-- takes, which fails the upload on anything else.
local function iso_date(text)
  text = trim(text)
  local year, month, day = text:match("^(%d%d%d%d)%-(%d%d)%-(%d%d)")
  if not year then
    day, month, year = text:match("^(%d%d?)[/%.%-](%d%d?)[/%.%-](%d%d%d%d)$")
  end
  if not year then
    local word
    day, word, year = text:match("^(%d%d?)e?r?%s+([%a\128-\255]+)%.?%s+(%d%d%d%d)$")
    word = word and word:lower():gsub("\195\137", "\195\169"):gsub("\195\155", "\195\187")
    month = word and FRENCH_MONTHS[word]
  end
  year, month, day = tonumber(year), tonumber(month), tonumber(day)
  if not year or not month or not day or month < 1 or month > 12 or day < 1 then
    return nil
  end
  local leap = (year % 4 == 0 and year % 100 ~= 0) or year % 400 == 0
  local days = ({ 31, leap and 29 or 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31 })[month]
  if day > days then
    return nil
  end
  return string.format("%04d-%02d-%02d", year, month, day)
end

-- ---------------------------------------------------------------------------------------------
-- Document attributes: each builds one `fyde.save_document` `attributes` value, tagged with its
-- type, from what a site gives, or nil for anything it can't read, so that a table of them
-- simply leaves that attribute out (`attributes = { total_amount = helpers.amount(cell) }`).
-- ---------------------------------------------------------------------------------------------

-- The number `value` is (a Lua number, or text like `"1 234,56 €"`, `"-12.5"`, `"1.234,56"`,
-- `"1,234.56"`), else nil. With both `,` and `.` the last one is the decimal separator; a lone
-- `,` or `.` is a decimal one, several are thousands separators. Spaces, an apostrophe, a
-- currency sign or unit around the digits are ignored; a `-` before the digits makes it negative.
local function parse_number(value)
  if type(value) == "number" then
    return value == value and value ~= math.huge and value ~= -math.huge and value or nil
  end
  if type(value) ~= "string" then
    return nil
  end
  local text = value:gsub("\u{2212}", "-"):gsub("\u{a0}", ""):gsub("\u{202f}", ""):gsub("[%s']", "")
  local negative = text:find("^[^%d]*%-") ~= nil
  text = (text:match("%d[%d%.,]*") or ""):gsub("[%.,]+$", "")
  if text == "" then
    return nil
  end
  local commas, dots = select(2, text:gsub(",", "")), select(2, text:gsub("%.", ""))
  local decimal
  if commas > 0 and dots > 0 then
    decimal = text:match(".*([,%.])")
  elseif commas == 1 then
    decimal = ","
  elseif dots == 1 then
    decimal = "."
  end
  local int, frac = text, ""
  if decimal then
    int, frac = text:match("^(.*)%" .. decimal .. "(%d*)$")
  end
  local number = tonumber((int:gsub("[%.,]", "")) .. "." .. (frac ~= "" and frac or "0"))
  if not number then
    return nil
  end
  return negative and -number or number
end

-- An `amount` of `currency` (an ISO 4217 code, `"EUR"` when nil) from `value` in major units:
-- a number (`12.5`) or text (`"1 234,56 €"`), else nil. Cents are rounded to the nearest.
local function amount(value, currency)
  local number = parse_number(value)
  if not number then
    return nil
  end
  local cents = number < 0 and -math.floor(-number * 100 + 0.5) or math.floor(number * 100 + 0.5)
  return { type = "amount", value = { minor_units = math.tointeger(cents), currency = currency or "EUR" } }
end

-- An `amount` of `currency` (`"EUR"` when nil) from `value` already in minor units (cents),
-- as many APIs give them: an integer or integer text, else nil.
local function minor_amount(value, currency)
  local number = parse_number(value)
  if not number or number ~= math.floor(number) then
    return nil
  end
  return { type = "amount", value = { minor_units = math.tointeger(number), currency = currency or "EUR" } }
end

-- A `date` from what `iso_date` reads, else nil.
local function date_value(text)
  local iso = type(text) == "string" and iso_date(text) or nil
  return iso and { type = "date", value = iso } or nil
end

-- The `period_start` and `period_end` `date`s of calendar month `month` (1-12) of `year`
-- (numbers or digit text), else nil, nil: `local first, last = helpers.month_period(2025, 2)`.
local function month_period(year, month)
  year, month = tonumber(year), tonumber(month)
  if not year or not month or month < 1 or month > 12 or year ~= math.floor(year) or month ~= math.floor(month) then
    return nil, nil
  end
  local last = iso_date(string.format("31/%d/%d", month, year))
    or iso_date(string.format("30/%d/%d", month, year))
    or iso_date(string.format("29/%d/%d", month, year))
    or iso_date(string.format("28/%d/%d", month, year))
  return { type = "date", value = string.format("%04d-%02d-01", year, month) }, { type = "date", value = last }
end

-- A `string` of `value` (text or a number) with its whitespace collapsed, else nil (also when
-- blank). Cut at 1024 bytes, the longest an attribute's text may be.
local function string_value(value)
  if type(value) == "number" then
    value = math.tointeger(value) and tostring(math.tointeger(value)) or tostring(value)
  end
  if type(value) ~= "string" then
    return nil
  end
  value = trim(value:gsub("%s+", " "))
  if value == "" then
    return nil
  end
  if #value > 1024 then
    value = value:sub(1, 1024):gsub("[\128-\191]*$", ""):gsub("[\192-\255]$", "")
  end
  return { type = "string", value = value }
end

-- An `integer` from `value` (a number or text holding a whole number), else nil.
local function integer_value(value)
  local number = parse_number(value)
  if not number or number ~= math.floor(number) then
    return nil
  end
  return { type = "integer", value = math.tointeger(number) }
end

-- A `float` from `value` (a number or text like `"152,3 kWh"`), else nil.
local function float_value(value)
  local number = parse_number(value)
  return number and { type = "float", value = number + 0.0 } or nil
end

-- Asks the user for a one-time code through fyde.input.ask; an unanswered/empty prompt (or no
-- input handler at all, e.g. an unattended run) is an MFA failure.
local function ask_code(question)
  local ok, code = pcall(fyde.input.ask, question)
  if not ok or type(code) ~= "string" or trim(code) == "" then
    fail(MFA_FAILED, "no one-time code was provided")
  end
  return (code:gsub("%s", ""))
end

-- ---------------------------------------------------------------------------------------------
-- Encoding
-- ---------------------------------------------------------------------------------------------

-- Decodes base64url (or plain base64; padding and any other stray characters are ignored),
-- e.g. a JWT segment.
local function base64url_decode(s)
  local alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
  s = s:gsub("-", "+"):gsub("_", "/"):gsub("[^%w%+/]", "")
  local bits = s:gsub(".", function(c)
    local v = alphabet:find(c, 1, true) - 1
    local out = ""
    for i = 6, 1, -1 do
      out = out .. ((v >> (i - 1)) & 1)
    end
    return out
  end)
  return (bits:gsub("%d%d%d?%d?%d?%d?%d?%d?", function(byte)
    if #byte ~= 8 then
      return ""
    end
    return string.char(tonumber(byte, 2))
  end))
end

-- Percent-encodes everything but RFC 3986 unreserved characters, for a query-string value.
local function url_encode(s)
  return (tostring(s):gsub("[^%w%-_%.~]", function(c)
    return string.format("%%%02X", c:byte())
  end))
end

-- ---------------------------------------------------------------------------------------------
-- Plain HTTP (`fyde.http`/`fyde.html`/`fyde.json`)
-- ---------------------------------------------------------------------------------------------

local function absolute(base, href)
  if not href or href == "" then
    return base
  end
  href = href:gsub("&amp;", "&")
  if href:match("^https?://") then
    return href
  end
  local origin = base:match("^(https?://[^/]+)")
  if href:sub(1, 2) == "//" then
    return base:match("^(https?:)") .. href
  end
  if href:sub(1, 1) == "/" then
    return origin .. href
  end
  if href:sub(1, 1) == "?" then
    return (base:gsub("%?.*$", "")) .. href
  end
  local dir = (base:gsub("[?#].*$", "")):match("^(https?://.*/)") or (origin .. "/")
  return dir .. href
end

-- Form login helper (`signin({ formSelector })`-style): reads the first form matching
-- `selector` on `page` (a fyde.http response) and returns its absolute action URL plus every
-- named input's current value (unchecked checkboxes/radios left out, like a browser does).
local function read_form(page, selector)
  local form = fyde.html.select(page.body, selector)[1]
  if not form then
    return nil
  end
  local fields = {}
  for _, input in ipairs(fyde.html.select(form.html, "input[name]")) do
    local kind = (input.attrs.type or "text"):lower()
    if (kind ~= "checkbox" and kind ~= "radio") or input.attrs.checked then
      fields[input.attrs.name] = input.attrs.value or ""
    end
  end
  return absolute(page.url, form.attrs.action), fields
end

-- Fills `values` into the form matching `selector` on `page` and posts it.
local function submit_form(page, selector, values, headers)
  local action, fields = read_form(page, selector)
  if not action then
    error("no form matching '" .. selector .. "' on " .. tostring(page.url))
  end
  for name, value in pairs(values) do
    fields[name] = value
  end
  return fyde.http.post_form(action, fields, headers)
end

local function has(page_or_html, selector)
  local html = type(page_or_html) == "table" and page_or_html.body or page_or_html
  return #fyde.html.select(html or "", selector) > 0
end

local function json_or_nil(body)
  local ok, value = pcall(fyde.json.decode, body or "")
  if ok then
    return value
  end
  return nil
end

-- Saved-URL tracking: every URL a document was saved from is recorded in
-- `fyde.session.saved_urls` (persisted with the rest of the session, even when the run fails
-- later), so the next run can skip downloading it again.
local function already_saved(url)
  local saved = fyde.session.saved_urls
  return saved ~= nil and saved[url] == true
end

local function mark_saved(url)
  fyde.session.saved_urls = fyde.session.saved_urls or {}
  fyde.session.saved_urls[url] = true
end

-- Downloads `url` and saves it as `filename` when it really is a PDF; returns true on success.
-- A URL a previous run already saved a document from is skipped without downloading (and
-- counts as a success), unless `opts.refresh` is set: use it for a fixed URL whose document
-- changes over time (e.g. a dated certificate).
local function save_pdf(url, filename, fields, headers, opts)
  local refresh = opts and opts.refresh
  if not refresh and already_saved(url) then
    fyde.log.debug("skipping " .. filename .. ": already saved by a previous run")
    return true
  end
  local resp = fyde.http.download(url, headers)
  local content_type = resp.content_type or ""
  local is_pdf = content_type:find("pdf", 1, true) or (resp.body or ""):sub(1, 4) == "%PDF"
  if resp.status == 200 and is_pdf then
    fyde.save_document(sanitize(filename), resp.body, fields)
    if not refresh then
      mark_saved(url)
    end
    return true
  end
  fyde.log.warn(string.format("skipping %s (status %d, content-type %s)", filename, resp.status, content_type))
  return false
end

-- ---------------------------------------------------------------------------------------------
-- Embedded browser (`fyde.browser`)
-- ---------------------------------------------------------------------------------------------

-- `wait_for` only waits for a selector to appear, so sleeping means waiting on one that never
-- exists.
local function sleep(ms)
  pcall(function()
    fyde.browser:wait_for("#__fyde_scraper_sleep__", ms)
  end)
end

local function page_html()
  local ok, html = pcall(function()
    return fyde.browser:html()
  end)
  return ok and html or ""
end

local function present(selector)
  return #fyde.html.select(page_html(), selector) > 0
end

local function page_text()
  local body = fyde.html.select(page_html(), "body")[1]
  return body and body.text or ""
end

-- Polls the current page until one of `states` matches and returns its name (or nil after
-- `timeout_ms`). Each state is `{ name, selector = css }` or `{ name, text = { needles } }`.
-- Polling in short chunks also survives `fyde.browser:open` not waiting for navigation (a
-- `wait_for` issued against the previous page just times out and gets retried).
local function wait_state(states, timeout_ms)
  local waited = 0
  repeat
    local html = page_html()
    local text
    for _, state in ipairs(states) do
      if state.selector and #fyde.html.select(html, state.selector) > 0 then
        return state[1]
      end
      if state.text then
        if not text then
          local body = fyde.html.select(html, "body")[1]
          text = body and body.text or ""
        end
        if contains_any(text, state.text) then
          return state[1]
        end
      end
    end
    sleep(1000)
    waited = waited + 1000
  until waited >= (timeout_ms or 30000)
  return nil
end

local function open_and_wait(url, states, timeout_ms)
  fyde.browser:open(url)
  sleep(1500)
  return wait_state(states, timeout_ms)
end

-- Fills the first present selector of each candidate list.
local function fill_first(selectors, value)
  for _, selector in ipairs(selectors) do
    if present(selector) then
      fyde.browser:fill(selector, value)
      return selector
    end
  end
  error("none of " .. table.concat(selectors, ", ") .. " is on the page")
end

local function click_first(selectors)
  for _, selector in ipairs(selectors) do
    if present(selector) then
      fyde.browser:click(selector)
      return selector
    end
  end
  error("none of " .. table.concat(selectors, ", ") .. " is on the page")
end

-- Clicks `selector` (a download link/button) and saves what the browser downloads.
local function browser_save(selector, filename, fields)
  local ok, bytes = pcall(function()
    return fyde.browser:download(selector, 60000)
  end)
  if ok and type(bytes) == "string" and bytes:sub(1, 4) == "%PDF" then
    fyde.save_document(sanitize(filename), bytes, fields)
    return true
  end
  fyde.log.warn("could not download " .. filename .. ": " .. tostring(ok and "not a PDF" or bytes))
  return false
end

return {
  INVALID_CREDENTIALS = INVALID_CREDENTIALS,
  MFA_FAILED = MFA_FAILED,
  fail = fail,
  contains = contains,
  contains_any = contains_any,
  trim = trim,
  sanitize = sanitize,
  iso_date = iso_date,
  parse_number = parse_number,
  amount = amount,
  minor_amount = minor_amount,
  date_value = date_value,
  month_period = month_period,
  string_value = string_value,
  integer_value = integer_value,
  float_value = float_value,
  ask_code = ask_code,
  base64url_decode = base64url_decode,
  url_encode = url_encode,
  absolute = absolute,
  read_form = read_form,
  submit_form = submit_form,
  has = has,
  json_or_nil = json_or_nil,
  already_saved = already_saved,
  mark_saved = mark_saved,
  save_pdf = save_pdf,
  sleep = sleep,
  page_html = page_html,
  present = present,
  page_text = page_text,
  wait_state = wait_state,
  open_and_wait = open_and_wait,
  fill_first = fill_first,
  click_first = click_first,
  browser_save = browser_save,
}
