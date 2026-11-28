//! Autocommand setup for Neovim

use nvim_oxi::{
    self as oxi,
    api::{self, opts::CreateAugroupOpts, Buffer},
    libuv::AsyncHandle,
};

use crate::plugin::{get_im_window_state, get_state, Fcitx5Plugin};
use crate::{ignore_dbus_no_interface_error, utils::run_callback};
use std::sync::{Arc, Mutex};

/// Consumes a single Lua callback argument without deserializing it.
///
/// Using `()` fails in `nvim-oxi-luajit` when Neovim passes the autocmd event
/// table, and deserializing `AutocmdCallbackArgs` is unnecessary overhead when
/// the fields are unused.
#[derive(Clone)]
struct IgnoredArg;

impl oxi::lua::Poppable for IgnoredArg {
    unsafe fn pop(lstate: *mut oxi::lua::ffi::State) -> Result<Self, oxi::lua::Error> {
        if oxi::lua::ffi::lua_gettop(lstate) > 0 {
            oxi::lua::ffi::lua_pop(lstate, 1);
        }
        Ok(Self)
    }
}

/// Create an autocommand via Lua `vim.api.nvim_create_autocmd`.
///
/// Neovim 0.12.2 added `buf` to `Dict(create_autocmd)`, shifting the compile-time
/// keyset bitmask relative to `nvim-oxi`'s `CreateAutocmdOpts`. Calling the Lua
/// API avoids depending on the unstable C keyset struct layout.
fn create_autocmd<F>(
    events: &[&str],
    group: u32,
    buf: &Buffer,
    desc: &str,
    callback: F,
) -> oxi::Result<u32>
where
    F: Fn(IgnoredArg) -> bool + 'static,
{
    let nvim_create_autocmd: oxi::Function<(oxi::Array, oxi::Dictionary), u32> = unsafe {
        oxi::lua::with_state(|lstate| {
            use oxi::lua::ffi::*;
            use oxi::lua::Poppable;

            lua_getglobal(lstate, c"vim".as_ptr());
            lua_getfield(lstate, -1, c"api".as_ptr());
            lua_getfield(lstate, -1, c"nvim_create_autocmd".as_ptr());
            let func = oxi::Function::pop(lstate);
            lua_pop(lstate, 2);
            func
        })
    }?;

    let cb = oxi::Function::from_fn(callback);
    let events_arr = oxi::Array::from_iter(events.iter().copied());
    let mut opts = oxi::Dictionary::new();
    opts.insert("group", group);
    opts.insert("buffer", buf.handle());
    opts.insert("desc", desc);
    opts.insert("callback", cb.clone());

    let res = nvim_create_autocmd
        .call((events_arr, opts))
        .map_err(oxi::Error::from);

    // Release our temporary registry refs; Neovim retains its own ref to `cb`.
    nvim_create_autocmd.remove_from_lua_registry();
    cb.remove_from_lua_registry();

    res
}

/// Setup autocommands for input method switching
pub fn register_autocommands(
    state: Arc<Mutex<Fcitx5Plugin>>,
    trigger: AsyncHandle,
    buf: &Buffer,
) -> oxi::Result<()> {
    let mut state_guard = state.lock().unwrap();

    // If already registered, clean up first
    if let Some(augroup_id) = state_guard.augroup_id.get(&buf.handle()) {
        api::del_augroup_by_id(*augroup_id)?;
    }

    // Create augroup for our autocommands
    let augroup_id = api::create_augroup(
        &format!("fcitx5-ui-rs-nvim-buf#{}", buf.handle()),
        &CreateAugroupOpts::builder().clear(true).build(),
    )?;
    state_guard.augroup_id.insert(buf.handle(), augroup_id);

    // Ensure we have controller and ctx
    let ctx = state_guard
        .ctx
        .get(&buf.handle())
        .expect("Input context not initialized"); // FIXME: we probably do not want to panic here

    create_autocmd(
        &["InsertEnter"],
        augroup_id,
        buf,
        "Switch to Pinyin input method when entering insert mode",
        {
            let state_ref = state.clone();
            let buf = buf.clone();
            move |_| {
                run_callback("InsertEnter autocmd", false, || -> oxi::Result<bool> {
                    let insertmode = api::get_vvar::<String>("insertmode")?;
                    if insertmode != "i" {
                        return Ok(false);
                    }

                    let state_guard = state_ref.lock().unwrap();
                    if !state_guard.initialized(&buf) {
                        return Ok(false);
                    }
                    ignore_dbus_no_interface_error!(state_guard.activate_im(&buf));
                    Ok(false) // NB: return false to keep this autocmd
                })
            }
        },
    )?;

    create_autocmd(
        &["InsertLeave"],
        augroup_id,
        buf,
        "Switch to English input method when leaving insert mode",
        {
            let state_ref = state.clone();
            let buf = buf.clone();
            move |_| {
                run_callback("InsertLeave autocmd", false, || -> oxi::Result<bool> {
                    let state_guard = state_ref.lock().unwrap();
                    if !state_guard.initialized(&buf) {
                        return Ok(false);
                    }
                    ignore_dbus_no_interface_error!(state_guard.deactivate_im(&buf));
                    Ok(false) // NB: return false to keep this autocmd
                })
            }
        },
    )?;

    create_autocmd(
        &["WinLeave", "BufLeave"],
        augroup_id,
        buf,
        "Reset input context when leaving window or buffer",
        {
            let ctx_clone = ctx.clone();
            let state_ref = state.clone();
            let buf = buf.clone();
            move |_| {
                run_callback(
                    "WinLeave/BufLeave autocmd",
                    false,
                    || -> oxi::Result<bool> {
                        let state_guard = state_ref.lock().unwrap();
                        if !state_guard.initialized(&buf) {
                            return Ok(false);
                        }
                        ignore_dbus_no_interface_error!(ctx_clone.reset());
                        Ok(false) // NB: return false to keep this autocmd
                    },
                )
            }
        },
    )?;

    // Release the lock before setting up InsertCharPre autocmd
    drop(state_guard);

    // Set up the InsertCharPre event handler
    setup_insert_char_pre(trigger.clone(), buf)?;

    Ok(())
}

pub fn deregister_autocommands(
    state: Arc<Mutex<Fcitx5Plugin>>,
    buf: &Buffer,
) -> oxi::Result<()> {
    let mut state_guard = state.lock().unwrap();
    if let Some(augroup_id) = state_guard.augroup_id.remove(&buf.handle()) {
        api::del_augroup_by_id(augroup_id).map_err(|e| e.into())
    } else {
        Ok(())
    }
}

/// Setup InsertCharPre event to handle candidate selection
pub fn setup_insert_char_pre(trigger: AsyncHandle, buf: &Buffer) -> oxi::Result<()> {
    let state = get_state();
    let state_guard = state.lock().unwrap();

    // Only proceed if initialized
    if !state_guard.initialized(buf) {
        return Ok(());
    }

    let augroup_id = state_guard
        .augroup_id
        .get(&buf.handle())
        .expect("Augroup should be initialized")
        .to_owned();
    let ctx_clone = state_guard.ctx.get(&buf.handle()).unwrap().clone();

    // Drop lock before creating autocmd
    drop(state_guard);

    // Get a reference to the candidate state
    let im_window_state = get_im_window_state();

    create_autocmd(
        &["InsertCharPre"],
        augroup_id,
        buf,
        "Process key events for Fcitx5 input method",
        move |_| {
            run_callback("InsertCharPre autocmd", false, || -> oxi::Result<bool> {
                // Get the character being inserted using the Neovim API
                let char_arg = if let Ok(char_obj) = api::get_vvar::<String>("char") {
                    char_obj
                } else {
                    return Ok(false);
                };
                let char_arg = char_arg.as_str();

                if char_arg.is_empty() {
                    return Ok(false);
                }

                // Clone state for use inside callback
                let im_window_state_clone = im_window_state.clone();
                let mut guard = im_window_state_clone.lock().unwrap();

                // Get the first character (should be only one)
                let c = char_arg.chars().next().unwrap();

                // Send key to Fcitx5
                let code = fcitx5_dbus::utils::key_event::KeyVal::from_char(c);
                let state = fcitx5_dbus::utils::key_event::KeyState::NoState;

                // Process the key in Fcitx5
                if let Ok(accept) =
                    ctx_clone.process_key_event(code, 0, state, false, 0)
                {
                    if accept {
                        api::set_vvar("char", "")?;
                    }
                }

                // After processing key:
                guard.mark_for_update(); // Mark that content needs updating

                // Schedule an update on main thread
                trigger.send()?;

                Ok(false)
            })
        },
    )?;

    Ok(())
}
