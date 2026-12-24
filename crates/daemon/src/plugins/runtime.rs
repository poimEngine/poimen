//! Inside the plugin's process: one restricted Lua state that answers one message at a time.

use super::{FromHost, MAX_TEXT_CHARS, ToHost};
use mlua::{ChunkMode, Function, Lua, LuaSerdeExt};
use poimen_config::plugins::MAX_CODE_BYTES;
use poimen_protocol::{read_frame, write_frame};
use std::cell::RefCell;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::mpsc;

/// The events of API 1.
const EVENTS: [&str; 1] = ["session.exited"];

/// Serve the supervisor on standard input until it closes the channel.
pub fn run_host() -> Result<(), String> {
    let usage = |_| "plugin-host is started by the daemon".to_string();
    let mut channel = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(UnixStream::from)
        .map_err(|e| e.to_string())?;
    let mut reader = channel.try_clone().map_err(|e| e.to_string())?;
    let ToHost::Start { id, code_len } = read_frame(&mut reader).map_err(usage)? else {
        return Err("expected the plugin first".into());
    };
    if u64::from(code_len) > MAX_CODE_BYTES {
        return Err("the plugin is too large".into());
    }
    let mut code = vec![0; code_len as usize];
    reader.read_exact(&mut code).map_err(|e| e.to_string())?;

    // This thread keeps reading while Lua runs. When the supervisor goes away, however it does,
    // the channel closes and the process ends here even if the plugin is in a loop.
    let (tx, calls) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            while let Ok(message) = read_frame::<_, ToHost>(&mut reader) {
                if tx.send(message).is_err() {
                    break;
                }
            }
            std::process::exit(0);
        })
        .map_err(|e| e.to_string())?;

    let mut answer = |result: mlua::Result<Option<String>>| {
        let message = match result {
            Ok(notice) => FromHost::Done { notice },
            Err(e) if out_of_memory(&e) => FromHost::Memory,
            Err(e) => FromHost::Failed {
                reason: e.to_string().chars().take(MAX_TEXT_CHARS).collect(),
            },
        };
        write_frame(&mut channel, &message).map_err(|_| "the channel is closed".to_string())
    };
    let runtime = match Runtime::load(&id, &code) {
        Ok(runtime) => runtime,
        Err(e) => return answer(Err(e)),
    };
    answer(Ok(None))?;
    while let Ok(ToHost::Call { event, payload }) = calls.recv() {
        answer(runtime.call(&event, &payload))?;
    }
    Ok(())
}

/// Memory errors inside a callback arrive wrapped.
fn out_of_memory(e: &mlua::Error) -> bool {
    match e {
        mlua::Error::MemoryError(_) => true,
        mlua::Error::CallbackError { cause, .. } => out_of_memory(cause),
        _ => false,
    }
}

type Handlers = Rc<RefCell<[Option<Function>; EVENTS.len()]>>;

/// `None` outside an event. Inside, the notice the handler asked for, if any.
type Notice = Rc<RefCell<Option<Option<String>>>>;

struct Runtime {
    handlers: Handlers,
    notice: Notice,
    lua: Lua,
}

fn index(event: &str) -> mlua::Result<usize> {
    EVENTS
        .iter()
        .position(|e| *e == event)
        .ok_or_else(|| mlua::Error::runtime(format!("unknown event {event:?}")))
}

impl Runtime {
    fn load(id: &str, code: &[u8]) -> mlua::Result<Self> {
        let (lua, env) = poimen_config::restricted_lua()?;
        let handlers = Handlers::default();
        let api = lua.create_table()?;
        let registered = handlers.clone();
        api.set(
            "on",
            lua.create_function(move |_, (event, handler): (String, Function)| {
                let slot = &mut registered.borrow_mut()[index(&event)?];
                if slot.is_some() {
                    return Err(mlua::Error::runtime(format!(
                        "{event:?} already has a handler"
                    )));
                }
                *slot = Some(handler);
                Ok(())
            })?,
        )?;
        let notice = Notice::default();
        let asked = notice.clone();
        api.set(
            "notify",
            lua.create_function(move |_, text: mlua::String| {
                match &mut *asked.borrow_mut() {
                    None => Err(mlua::Error::runtime("notify only works inside an event")),
                    Some(Some(_)) => Err(mlua::Error::runtime("only one notice per event")),
                    Some(slot) => {
                        // Cut before copying: this memory is outside the Lua limit.
                        let bytes = text.as_bytes();
                        let head = &bytes[..bytes.len().min(4 * MAX_TEXT_CHARS)];
                        let text = String::from_utf8_lossy(head);
                        *slot = Some(text.chars().take(MAX_TEXT_CHARS).collect());
                        Ok(())
                    }
                }
            })?,
        )?;
        env.set("poimen", api)?;
        lua.load(code)
            .set_mode(ChunkMode::Text)
            .set_environment(env)
            .set_name(format!("={id}/main.lua"))
            .exec()?;
        Ok(Self {
            handlers,
            notice,
            lua,
        })
    }

    fn call(&self, event: &str, payload: &serde_json::Value) -> mlua::Result<Option<String>> {
        let handler = self.handlers.borrow()[index(event)?].clone();
        let Some(handler) = handler else {
            return Ok(None);
        };
        *self.notice.borrow_mut() = Some(None);
        handler.call::<()>(self.lua.to_value(payload)?)?;
        Ok(self.notice.borrow_mut().take().flatten())
    }
}
