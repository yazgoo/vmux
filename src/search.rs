//! Fuzzy search of the nvim buffers (terminals and files) of all the running
//! vmux sessions, to jump to the session, window and line of a match.

use nvim_rs::Value;
use skim::prelude::*;
use std::collections::HashSet;
use std::time::Duration;
use tokio::runtime::Handle;

/// Max length (in chars) of an indexed line.
const MAX_LINE_CHARS: usize = 300;
/// Only the last lines of terminal buffers are indexed.
const MAX_TERMINAL_LINES: i64 = 2000;
/// Only the first lines of file buffers are indexed.
const MAX_FILE_LINES: i64 = 5000;
const BUFFERS_TIMEOUT: Duration = Duration::from_secs(1);

/// Where to jump: a buffer (and 1-based line) of a session's nvim.
#[derive(Debug, PartialEq)]
pub struct JumpTarget {
    pub display_name: String,
    pub server_file: String,
    pub buf: i64,
    pub line: i64,
}

pub struct SearchItem {
    text: String,
    pub target: Arc<JumpTarget>,
}

impl SkimItem for SearchItem {
    fn text(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.text)
    }
}

/// The searchable lines of a buffer.
#[derive(Debug, PartialEq)]
struct BufferLines {
    buf: i64,
    is_terminal: bool,
    title: String,
    /// (1-based line number, text)
    lines: Vec<(i64, String)>,
}

/// Lua returning, for each loaded file or terminal buffer, its number, kind,
/// title and lines (the last ones for terminals, the first ones for files),
/// with the 0-based index of the first returned line.
const BUFFERS_LUA: &str = r#"
local args = {...}
local max_term, max_file = args[1], args[2]
local res = {}
for _, buf in ipairs(vim.api.nvim_list_bufs()) do
  local bt = vim.bo[buf].buftype
  if vim.api.nvim_buf_is_loaded(buf) and (bt == '' or bt == 'terminal') then
    local n = vim.api.nvim_buf_line_count(buf)
    local name = vim.api.nvim_buf_get_name(buf)
    local start, stop, title
    if bt == 'terminal' then
      start, stop = math.max(0, n - max_term), n
      title = vim.b[buf].term_title
      if title == nil or title == '' then title = name end
      -- until the program sets one, the title is the buffer name:
      -- term://<cwd>//<pid>:<command> -> <command>
      title = title:match('^term://.-//%d+:(.*)$') or title
    else
      start, stop = 0, math.min(n, max_file)
      title = vim.fn.fnamemodify(name, ':~:.')
    end
    local lines = vim.api.nvim_buf_get_lines(buf, start, stop, false)
    for i, l in ipairs(lines) do
      lines[i] = (l:gsub('%s+$', ''))
    end
    table.insert(res, {
      buf = buf,
      kind = bt == 'terminal' and 'term' or 'file',
      title = title,
      start = start,
      lines = lines,
    })
  end
end
return res
"#;

/// Lua focusing a buffer, given `(buf, line)`: go to a window showing it, or
/// open it in a new tab, then move to the line for file buffers. Returns
/// whether the buffer still exists.
pub const FOCUS_LUA: &str = r#"
local buf, line = ...
if not vim.api.nvim_buf_is_valid(buf) then return false end
local target
for _, tab in ipairs(vim.api.nvim_list_tabpages()) do
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(tab)) do
    if vim.api.nvim_win_get_buf(win) == buf then
      vim.api.nvim_set_current_tabpage(tab)
      vim.api.nvim_set_current_win(win)
      target = win
      break
    end
  end
  if target then break end
end
if not target then
  vim.cmd('tabnew')
  local scratch = vim.api.nvim_get_current_buf()
  vim.api.nvim_win_set_buf(0, buf)
  if scratch ~= buf and vim.api.nvim_buf_is_valid(scratch) then
    vim.api.nvim_buf_delete(scratch, {})
  end
  target = vim.api.nvim_get_current_win()
end
if vim.bo[buf].buftype ~= 'terminal' and line > 0 then
  line = math.min(line, vim.api.nvim_buf_line_count(buf))
  vim.api.nvim_win_set_cursor(target, {line, 0})
  vim.cmd('normal! zz')
end
return true
"#;

/// Fills `tx` with one item per buffer line of every running session. Meant to
/// run in a background thread so that the search screen shows up immediately;
/// stops as soon as skim is gone.
pub fn produce_items(handle: Handle, session_group: String, tx: SkimItemSender) {
    let sessions = match crate::list_sessions(&session_group) {
        Ok(sessions) => sessions,
        Err(e) => {
            log::debug!("search: could not list sessions: {}", e);
            return;
        }
    };
    for session in sessions {
        let server_file = format!("/tmp/vim-server-{}", session.display_name);
        let args = vec![Value::from(MAX_TERMINAL_LINES), Value::from(MAX_FILE_LINES)];
        let buffers = match handle.block_on(crate::exec_lua(
            BUFFERS_LUA,
            args,
            &server_file,
            BUFFERS_TIMEOUT,
        )) {
            Ok(value) => parse_buffers(&value),
            Err(e) => {
                log::debug!("search: buffers of {} failed: {}", server_file, e);
                continue;
            }
        };
        for buffer in buffers {
            let prefix = if buffer.is_terminal {
                format!("{} │ term: {}", session.display_name, buffer.title)
            } else {
                format!("{} │ {}", session.display_name, buffer.title)
            };
            for (line, text) in buffer.lines {
                let item = SearchItem {
                    text: format!("{} │ {}", prefix, text),
                    target: Arc::new(JumpTarget {
                        display_name: session.display_name.clone(),
                        server_file: server_file.clone(),
                        buf: buffer.buf,
                        line,
                    }),
                };
                if tx.send(Arc::new(item)).is_err() {
                    return;
                }
            }
        }
    }
}

fn map_get<'a>(map: &'a Value, key: &str) -> Option<&'a Value> {
    map.as_map()?
        .iter()
        .find(|(k, _)| k.as_str() == Some(key))
        .map(|(_, v)| v)
}

/// Lines mostly made of block elements: images drawn in the terminal (such as
/// the vmux wallpaper), not worth searching.
fn is_block_art(line: &str) -> bool {
    let (mut blocks, mut total) = (0, 0);
    for c in line.chars() {
        total += 1;
        if ('\u{2580}'..='\u{259F}').contains(&c) {
            blocks += 1;
        }
    }
    blocks * 2 > total
}

fn parse_buffers(value: &Value) -> Vec<BufferLines> {
    let buffers = match value.as_array() {
        Some(buffers) => buffers,
        None => return vec![],
    };
    buffers
        .iter()
        .filter_map(|b| {
            let buf = map_get(b, "buf")?.as_i64()?;
            let is_terminal = map_get(b, "kind").and_then(|k| k.as_str()) == Some("term");
            let title = map_get(b, "title")
                .and_then(|t| t.as_str())
                .filter(|t| !t.is_empty())
                .unwrap_or(if is_terminal { "terminal" } else { "[No Name]" })
                .to_string();
            let start = map_get(b, "start").and_then(|s| s.as_i64()).unwrap_or(0);
            let mut seen = HashSet::new();
            let lines = map_get(b, "lines")?
                .as_array()?
                .iter()
                .enumerate()
                .filter_map(|(i, line)| {
                    let text = line.as_str()?.trim();
                    if text.is_empty() || is_block_art(text) {
                        return None;
                    }
                    let text: String = text.chars().take(MAX_LINE_CHARS).collect();
                    if !seen.insert(text.clone()) {
                        return None;
                    }
                    Some((start + i as i64 + 1, text))
                })
                .collect();
            Some(BufferLines {
                buf,
                is_terminal,
                title,
                lines,
            })
        })
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;

    fn buffer(buf: i64, kind: &str, title: Option<&str>, start: i64, lines: Vec<&str>) -> Value {
        let mut map = vec![
            (Value::from("buf"), Value::from(buf)),
            (Value::from("kind"), Value::from(kind)),
            (Value::from("start"), Value::from(start)),
            (
                Value::from("lines"),
                Value::Array(lines.into_iter().map(Value::from).collect()),
            ),
        ];
        if let Some(title) = title {
            map.push((Value::from("title"), Value::from(title)));
        }
        Value::Map(map)
    }

    #[test]
    fn test_parse_buffers() {
        let value = Value::Array(vec![
            buffer(
                1,
                "term",
                Some("zsh"),
                100,
                vec!["▄▜██▄▜███▄▄██ x", "", "$ make", "  $ make  ", "ok"],
            ),
            buffer(2, "file", Some("src/main.rs"), 0, vec!["fn main() {", "}"]),
            buffer(3, "term", None, 0, vec!["prompt"]),
            buffer(4, "file", Some(""), 0, vec![]),
        ]);
        assert_eq!(
            parse_buffers(&value),
            vec![
                BufferLines {
                    buf: 1,
                    is_terminal: true,
                    title: "zsh".into(),
                    lines: vec![(103, "$ make".into()), (105, "ok".into())],
                },
                BufferLines {
                    buf: 2,
                    is_terminal: false,
                    title: "src/main.rs".into(),
                    lines: vec![(1, "fn main() {".into()), (2, "}".into())],
                },
                BufferLines {
                    buf: 3,
                    is_terminal: true,
                    title: "terminal".into(),
                    lines: vec![(1, "prompt".into())],
                },
                BufferLines {
                    buf: 4,
                    is_terminal: false,
                    title: "[No Name]".into(),
                    lines: vec![],
                },
            ]
        );
    }

    #[test]
    fn test_parse_buffers_not_an_array() {
        assert_eq!(parse_buffers(&Value::from(true)), vec![]);
    }

    #[test]
    fn test_long_lines_are_truncated() {
        let long = "é".repeat(MAX_LINE_CHARS + 10);
        let value = Value::Array(vec![buffer(1, "file", Some("f"), 0, vec![&long])]);
        let lines = &parse_buffers(&value)[0].lines;
        assert_eq!(lines[0].1.chars().count(), MAX_LINE_CHARS);
    }

    #[test]
    fn test_is_block_art() {
        assert!(is_block_art("███▙█▟███████▂█████"));
        assert!(!is_block_art("progress ███ 30%"));
        assert!(!is_block_art("plain text"));
    }
}
