//! Layer 0 safe RAII Win32 wrappers (DPAPI, ACLs, sparse overlapped I/O, JobObjects, PowerRequests, Registry, Mutex, Watchdog).

pub mod error;
pub mod fs_ops;
pub mod mutex;
pub mod process;
pub mod registry;

#[cfg(feature = "installer-full")]
pub mod shell_link;

#[cfg(feature = "full")]
pub mod acl;
#[cfg(feature = "full")]
pub mod dpapi;
#[cfg(feature = "full")]
pub mod fs_sparse;
#[cfg(feature = "full")]
pub mod job_object;
#[cfg(feature = "full")]
pub mod power;
#[cfg(feature = "full")]
pub mod sound;
#[cfg(feature = "full")]
pub mod watchdog;

pub use error::{Win32Error, Win32Result};
pub use fs_ops::{
    DISK_SAFETY_MARGIN_BYTES, DiskInfo, FAT32_MAX_FILE_SIZE_BYTES, check_disk_preflight,
    get_available_disk_bytes, get_long_path_no_verbatim, has_reparse_point_in_path,
    move_file_atomic, move_file_no_replace, move_to_recycle_bin, open_pinned_read_only_no_inherit,
    safe_delete_dir_no_follow, schedule_delete_on_reboot, strip_verbatim_prefix,
    write_zone_identifier,
};
pub use mutex::{
    INSTALLER_ACTIVE_MUTEX_NAME, InstallerMutexGuard, InstanceMutex, acquire_installer_mutex,
    instance_mutex_name, is_installer_mutex_active, is_named_mutex_active,
};
pub use process::{
    attach_parent_console_if_not_redirected, build_windows_command_line,
    disable_handle_inheritance, get_file_major_version, get_loopback_listener_pid,
    is_handle_inheritable, query_process_image_path, quote_windows_arg,
    spawn_detached_shell_execute,
};
pub use registry::{
    CHROMIUM_NATIVE_HOST_KEYS, CLASSES_MAGNET_KEY, CLASSES_TORRENT_EXT_KEY, CLASSES_TORRENT_PROGID,
    CLASSES_TORRENT_PROGID_KEY, FIREFOX_EXTENSION_ID, GECKO_NATIVE_HOST_KEYS,
    LEGACY_RUN_VALUE_NAME, NATIVE_MESSAGING_HOST_NAME, RUN_REG_KEY, RUN_VALUE_NAME, RegHive,
    RegView, UNINSTALL_REG_KEY, UninstallEntry, has_run_startup_entry,
    read_uninstall_install_location, reg_delete_tree, reg_delete_value, reg_read_dword,
    reg_read_sz, reg_write_dword, reg_write_sz, register_magnet_and_torrent,
    remove_native_host_keys, remove_run_startup_entry, remove_uninstall_entry,
    set_run_startup_entry, unregister_magnet_and_torrent, write_native_host_keys,
    write_uninstall_entry,
};

#[cfg(feature = "installer-full")]
pub use shell_link::{
    ShortcutSpec, create_or_update_shortcut, notify_shell_icon_cache,
    refresh_shortcut_icon_location, try_get_shortcut_target_path,
};

#[cfg(feature = "full")]
pub use acl::{
    DaclInspection, apply_restricted_dir_acl, apply_restricted_file_acl, create_restricted_file,
    get_local_app_data_dir, get_netbios_computer_name, get_windows_user_name, inspect_file_dacl,
};
#[cfg(feature = "full")]
pub use dpapi::{dpapi_protect, dpapi_unprotect};
#[cfg(feature = "full")]
pub use fs_sparse::SparsePartFile;
#[cfg(feature = "full")]
pub use job_object::{ManagedChild, ScopedJobObject};
#[cfg(feature = "full")]
pub use power::{
    PowerAction, PowerAwakeGuard, WakeTimerHandle, execute_power_action, hang_up_dialup,
    open_file_default, resolve_system32_tool_path, reveal_file_in_explorer, run_post_queue_command,
    schedule_wake_timer, suspend_system,
};
#[cfg(feature = "full")]
pub use sound::{SoundKind, play_system_beep, play_wav_or_system_sound, preview_sound};
#[cfg(feature = "full")]
pub use watchdog::{
    HEARTBEAT_MMF_SIZE_BYTES, HeartbeatMapping, current_utc_dotnet_ticks, heartbeat_mapping_name,
    run_crash_watchdog, scrub_sensitive_text,
};
