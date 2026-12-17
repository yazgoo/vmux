//! Unseen activity of the vmux sessions: which sessions changed (new terminal
//! output, edited files) since they were last left.
//!
//! On detach, a fingerprint of the session's buffers (their `changedtick`s) is
//! stored in the session's own nvim (`g:vmux_seen_tick`); the session list
//! compares it with the current one. Works with already running nvims, without
//! any plugin update.

use std::collections::HashSet;
use std::time::Duration;
use tokio::runtime::Handle;

/// Session list marker of the sessions with unseen activity.
pub const MARKER: &str = "●";

const MARK_SEEN_TIMEOUT: Duration = Duration::from_secs(1);
/// Kept short: the session list waits for it. A slow nvim just gets no marker.
const CHANGED_TIMEOUT: Duration = Duration::from_millis(300);

/// Lua defining `fingerprint()`: the `changedtick`s of the loaded file and
/// terminal buffers (terminal buffers get a new one on every output), and
/// their count.
const FINGERPRINT_LUA: &str = r#"
local function fingerprint()
  local sum, n = 0, 0
  for _, buf in ipairs(vim.api.nvim_list_bufs()) do
    local bt = vim.bo[buf].buftype
    if vim.api.nvim_buf_is_loaded(buf) and (bt == '' or bt == 'terminal') then
      sum = sum + vim.b[buf].changedtick
      n = n + 1
    end
  end
  return sum .. ':' .. n
end
"#;

fn mark_seen_lua() -> String {
    format!("{}\nvim.g.vmux_seen_tick = fingerprint()", FINGERPRINT_LUA)
}

/// Whether the fingerprint changed since the last mark (unknown when the
/// session was never marked, e.g. started by a previous vmux: not changed).
fn changed_lua() -> String {
    format!(
        "{}\nlocal seen = vim.g.vmux_seen_tick\nreturn seen ~= nil and seen ~= fingerprint()",
        FINGERPRINT_LUA
    )
}

/// Records the current state of the session's buffers as seen.
pub fn mark_seen(handle: &Handle, server_file: &str) {
    if let Err(e) = handle.block_on(crate::exec_lua(
        &mark_seen_lua(),
        vec![],
        server_file,
        MARK_SEEN_TIMEOUT,
    )) {
        log::debug!("activity: marking {} as seen failed: {}", server_file, e);
    }
}

/// Display names of the sessions which changed since they were last seen,
/// queried concurrently.
pub fn changed_sessions(handle: &Handle, display_names: &[String]) -> HashSet<String> {
    let code = changed_lua();
    handle.block_on(async {
        let tasks: Vec<_> = display_names
            .iter()
            .map(|display_name| {
                let code = code.clone();
                let display_name = display_name.clone();
                tokio::spawn(async move {
                    let server_file = crate::server_file_path(&display_name);
                    let changed =
                        match crate::exec_lua(&code, vec![], &server_file, CHANGED_TIMEOUT).await {
                            Ok(value) => value.as_bool().unwrap_or(false),
                            Err(e) => {
                                log::debug!("activity: checking {} failed: {}", server_file, e);
                                false
                            }
                        };
                    (display_name, changed)
                })
            })
            .collect();
        let mut changed = HashSet::new();
        for task in tasks {
            if let Ok((display_name, true)) = task.await {
                changed.insert(display_name);
            }
        }
        changed
    })
}
