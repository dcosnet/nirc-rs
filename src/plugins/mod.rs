//! Plugin/extension system — Phase 19.
//!
//! Provides a hook-based plugin architecture where plugins can register
//! handlers for specific events (message received, command issued, etc.).
//! Plugins can be loaded from `~/.nirc/plugins/` as shared libraries (.so/.dylib)
//! or registered at compile time via `PluginManager::register()`.
//!
//! ## Dynamic loading (N-3.1)
//!
//! Plugins loaded from `.so`/`.dylib` files must expose a C ABI function:
//!
//! ```c,ignore
//! extern "C" fn nirc_plugin_create() -> *mut dyn Plugin;
//! ```
//!
//! The library is `dlopen`'d, the factory function is called, and the
//! returned pointer is wrapped in a `Box` and registered normally.
//! The `PluginManager` holds the `Library` handle and unloads it on
//! `unregister` or drop.

#![allow(unsafe_code)]

use crate::core::command::Command;
use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// Events that plugins can hook into.
#[derive(Debug, Clone)]
pub enum HookEvent {
    /// A chat message was received from any protocol.
    MessageReceived(ChatMessage),
    /// The user issued a command (before execution).
    PreCommand(Command),
    /// A command was executed (after processing).
    PostCommand(&'static str),
    /// A protocol connected.
    ProtocolConnected { protocol: ProtocolType, server: String },
    /// A protocol disconnected.
    ProtocolDisconnected { protocol: ProtocolType, reason: String },
    /// The application is shutting down.
    Shutdown,
    /// Custom event with string payload.
    Custom { name: String, data: String },
}

/// Result of a hook invocation.
#[derive(Debug)]
pub enum HookResult {
    /// Let the event continue processing normally.
    Pass,
    /// Consume the event — prevent further processing.
    Consume,
    /// Modify the event (only meaningful for some events).
    Modified(HookEvent),
    /// Emit a response (e.g. send a message, show a notice).
    Response(String),
}

/// A plugin's identity and metadata.
#[derive(Debug, Clone)]
pub struct PluginMeta {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
}

/// Trait that all plugins must implement.
pub trait Plugin: Send + Sync {
    /// Return plugin metadata.
    fn meta(&self) -> &PluginMeta;

    /// Called when the plugin is loaded. Can return initial setup commands.
    fn on_load(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// Called when the plugin is unloaded.
    fn on_unload(&mut self) {}

    /// Handle a hook event. Return a HookResult to control processing.
    fn on_hook(&mut self, event: &HookEvent) -> HookResult {
        let _ = event;
        HookResult::Pass
    }

    /// Return a list of slash-commands this plugin registers.
    fn commands(&self) -> Vec<PluginCommand> {
        Vec::new()
    }

    /// Handle a custom command invocation.
    fn on_command(&mut self, _name: &str, _args: &[String]) -> Option<String> {
        None
    }
}

/// A slash-command registered by a plugin.
#[derive(Debug, Clone)]
pub struct PluginCommand {
    /// Command name (without the slash).
    pub name: String,
    /// Short help text.
    pub help: String,
    /// Minimum number of required arguments.
    pub min_args: usize,
}

/// A loaded plugin with its state.
struct LoadedPlugin {
    plugin: Box<dyn Plugin>,
    enabled: bool,
    /// If the plugin was loaded from a .so, hold the library handle to
    /// prevent premature unloading. None for compile-time plugins.
    _library: Option<libloading::Library>,
}

/// The plugin manager. Holds all loaded plugins and dispatches hooks.
pub struct PluginManager {
    plugins: HashMap<String, LoadedPlugin>,
    /// Registered custom commands: command_name → plugin_name.
    custom_commands: HashMap<String, String>,
    /// Plugin search directory.
    plugin_dir: PathBuf,
}

impl PluginManager {
    /// Create a new plugin manager.
    pub fn new() -> Self {
        let plugin_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nirc")
            .join("plugins");
        Self { plugins: HashMap::new(), custom_commands: HashMap::new(), plugin_dir }
    }

    /// Register a plugin (compile-time integration).
    pub fn register(&mut self, plugin: Box<dyn Plugin>) {
        self.register_with_library(plugin, None);
    }

    /// Internal: register a plugin, optionally keeping the .so handle alive.
    fn register_with_library(&mut self, plugin: Box<dyn Plugin>, library: Option<libloading::Library>) {
        let name = plugin.meta().name.clone();
        let commands: Vec<String> = plugin.commands().iter().map(|c| c.name.clone()).collect();
        for cmd in &commands {
            self.custom_commands.insert(cmd.clone(), name.clone());
        }
        let mut loaded = LoadedPlugin { plugin, enabled: true, _library: library };
        let startup_msgs = loaded.plugin.on_load();
        self.plugins.insert(name.clone(), loaded);
        info!(%name, commands = commands.len(), "Plugin registered");
        for msg in startup_msgs {
            debug!(%name, %msg, "Plugin startup message");
        }
    }

    /// N-3.1: Load all shared libraries from the plugin directory.
    ///
    /// Scans `~/.nirc/plugins/` for files matching `libnirc_*.so` (Linux) or
    /// `libnirc_*.dylib` (macOS). Each library must expose:
    ///
    /// ```c,ignore
    /// extern "C" fn nirc_plugin_create() -> *mut dyn nirc::plugins::Plugin
    /// ```
    ///
    /// Returns the number of plugins successfully loaded.
    pub fn load_from_dir(&mut self) -> usize {
        let dir = self.plugin_dir.clone();
        if !dir.exists() {
            debug!(path = %dir.display(), "Plugin directory does not exist, creating it");
            let _ = std::fs::create_dir_all(&dir);
            return 0;
        }

        let extensions = if cfg!(target_os = "macos") {
            ["dylib"]
        } else {
            ["so"]
        };

        let mut loaded = 0usize;
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                warn!(%e, path = %dir.display(), "Failed to read plugin directory");
                return 0;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase());
            let is_plugin = match &ext {
                Some(e) => extensions.iter().any(|&target| e == target),
                None => false,
            };
            if !is_plugin {
                continue;
            }

            // The library filename must start with "libnirc_" to avoid
            // accidentally loading non-nirc shared objects.
            let stem = path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if !stem.starts_with("libnirc_") {
                debug!(path = %path.display(), "Skipping non-nirc .so file");
                continue;
            }

            match self.load_plugin_from_path(&path) {
                Ok(()) => loaded += 1,
                Err(e) => warn!(path = %path.display(), %e, "Failed to load plugin"),
            }
        }

        info!(dir = %dir.display(), loaded, "Plugin directory scan complete");
        loaded
    }

    /// Load a single plugin from a shared library path.
    pub fn load_plugin_from_path(&mut self, path: &Path) -> Result<(), String> {
        unsafe {
            let library = libloading::Library::new(path)
                .map_err(|e| format!("dlopen failed: {e}"))?;

            // Look for the factory symbol: `nirc_plugin_create`.
            let factory: libloading::Symbol<
                unsafe extern "C" fn() -> *mut dyn Plugin,
            > = library.get(b"nirc_plugin_create")
                .map_err(|e| format!("symbol nirc_plugin_create not found: {e}"))?;

            let raw = factory();
            if raw.is_null() {
                return Err("nirc_plugin_create() returned null".into());
            }
            let plugin = Box::from_raw(raw);

            let name = plugin.meta().name.clone();
            info!(%name, path = %path.display(), "Dynamically loaded plugin");
            self.register_with_library(plugin, Some(library));
            Ok(())
        }
    }

    /// Unregister a plugin by name.
    pub fn unregister(&mut self, name: &str) -> bool {
        if let Some(mut loaded) = self.plugins.remove(name) {
            // Remove commands registered by this plugin.
            self.custom_commands.retain(|_, plugin_name| plugin_name != name);
            loaded.plugin.on_unload();
            info!(%name, "Plugin unregistered");
            true
        } else {
            false
        }
    }

    /// Enable or disable a plugin.
    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        if let Some(plugin) = self.plugins.get_mut(name) {
            plugin.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// List all loaded plugins.
    pub fn list_plugins(&self) -> Vec<(&str, bool)> {
        self.plugins.iter().map(|(name, loaded)| (name.as_str(), loaded.enabled)).collect()
    }

    /// Dispatch a hook event to all enabled plugins.
    ///
    /// Returns the first non-Pass result. If any plugin returns `Consume`,
    /// the event is not forwarded to further plugins.
    pub fn dispatch_hook(&mut self, event: &HookEvent) -> HookResult {
        for (name, loaded) in &mut self.plugins {
            if !loaded.enabled {
                continue;
            }
            match loaded.plugin.on_hook(event) {
                HookResult::Pass => continue,
                other => {
                    debug!(%name, "Plugin consumed/modified event");
                    return other;
                }
            }
        }
        HookResult::Pass
    }

    /// Try to handle a custom command via plugins.
    ///
    /// Returns the plugin's response string if handled, None otherwise.
    pub fn handle_command(&mut self, name: &str, args: &[String]) -> Option<String> {
        let plugin_name = self.custom_commands.get(name)?;
        let loaded = self.plugins.get_mut(plugin_name)?;
        if !loaded.enabled {
            return None;
        }
        loaded.plugin.on_command(name, args)
    }

    /// Check if a command name is registered by any plugin.
    pub fn is_plugin_command(&self, name: &str) -> bool {
        self.custom_commands.contains_key(name)
    }

    /// Get help text for a plugin command.
    pub fn command_help(&self, name: &str) -> Option<String> {
        let plugin_name = self.custom_commands.get(name)?;
        let loaded = self.plugins.get(plugin_name)?;
        if !loaded.enabled { return None; }
        loaded.plugin.commands().iter()
            .find(|c| c.name == name)
            .map(|c| c.help.clone())
    }

    /// Path to the plugin directory.
    pub fn plugin_dir(&self) -> &Path { &self.plugin_dir }

    /// List built-in (always-available) plugin commands.
    pub fn builtin_commands() -> Vec<PluginCommand> {
        vec![
            PluginCommand { name: "plugins".into(), help: "List loaded plugins".into(), min_args: 0 },
            PluginCommand { name: "plugin-load".into(), help: "Load a plugin by name".into(), min_args: 1 },
            PluginCommand { name: "plugin-unload".into(), help: "Unload a plugin by name".into(), min_args: 1 },
            PluginCommand { name: "plugin-enable".into(), help: "Enable a plugin".into(), min_args: 1 },
            PluginCommand { name: "plugin-disable".into(), help: "Disable a plugin".into(), min_args: 1 },
        ]
    }
}

impl Default for PluginManager {
    fn default() -> Self { Self::new() }
}

// ─── Example built-in plugins ────────────────────────────────────────────────

/// URL detector plugin — highlights URLs in messages.
pub struct UrlDetectorPlugin;

impl Plugin for UrlDetectorPlugin {
    fn meta(&self) -> &PluginMeta {
        use std::sync::OnceLock;
        static META: OnceLock<PluginMeta> = OnceLock::new();
        META.get_or_init(|| PluginMeta {
            name: "url-detector".to_owned(), version: "1.0.0".to_owned(),
            description: "Detects and marks URLs in chat messages".to_owned(),
            author: "nirc-rs".to_owned(),
        })
    }

    fn on_hook(&mut self, event: &HookEvent) -> HookResult {
        if let HookEvent::MessageReceived(msg) = event {
            let _has_url = msg.body.split_whitespace().any(|word| {
                word.starts_with("http://") || word.starts_with("https://") || word.starts_with("ftp://")
            });
            if _has_url {
                debug!(source = %msg.source, "URL detected in message");
            }
        }
        HookResult::Pass
    }
}

// NOTE: The old `LogPlugin` type was removed in 0.3.0 (D-3.7). It was replaced
// by `crate::logging::ChannelLogger` in 0.1.2, which provides per-channel
// naim-format logging. The hook-based plugin logger was never registered in
// production — only in the test below (which has also been removed).

#[cfg(test)]
mod tests {
    use super::*;

    fn test_msg(body: &str) -> ChatMessage {
        ChatMessage::text(ProtocolType::Irc, "#test", "alice", body, false)
    }

    #[test]
    fn register_and_dispatch() {
        let mut mgr = PluginManager::new();
        mgr.register(Box::new(UrlDetectorPlugin));
        assert_eq!(mgr.list_plugins().len(), 1);
        assert_eq!(mgr.list_plugins()[0].1, true); // enabled

        let msg = test_msg("check out https://example.com cool stuff");
        let result = mgr.dispatch_hook(&HookEvent::MessageReceived(msg));
        assert!(matches!(result, HookResult::Pass));
    }

    #[test]
    fn unregister_plugin() {
        let mut mgr = PluginManager::new();
        mgr.register(Box::new(UrlDetectorPlugin));
        assert!(mgr.unregister("url-detector"));
        assert!(mgr.list_plugins().is_empty());
    }

    #[test]
    fn disable_plugin() {
        let mut mgr = PluginManager::new();
        mgr.register(Box::new(UrlDetectorPlugin));
        mgr.set_enabled("url-detector", false);
        assert_eq!(mgr.list_plugins()[0].1, false);
    }

    #[test]
    fn custom_command_registration() {
        struct TestPlugin;
        impl Plugin for TestPlugin {
            fn meta(&self) -> &PluginMeta {
                use std::sync::OnceLock;
                static M: OnceLock<PluginMeta> = OnceLock::new();
                M.get_or_init(|| PluginMeta { name: "test".to_owned(), version: "0.1".to_owned(), description: "test".to_owned(), author: "test".to_owned() })
            }
            fn commands(&self) -> Vec<PluginCommand> {
                vec![PluginCommand { name: "greet".into(), help: "Say hello".into(), min_args: 0 }]
            }
            fn on_command(&mut self, name: &str, _args: &[String]) -> Option<String> {
                if name == "greet" { Some("Hello from plugin!".into()) } else { None }
            }
        }

        let mut mgr = PluginManager::new();
        mgr.register(Box::new(TestPlugin));
        assert!(mgr.is_plugin_command("greet"));
        let resp = mgr.handle_command("greet", &[]).unwrap();
        assert_eq!(resp, "Hello from plugin!");
    }
}