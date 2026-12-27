//! `zb-ffi` client session controller, native zero-copy surface binding, lock-free SPSC input
//! pipeline, 16-byte binary local IPC client, C ABI (`c-abi`), and FRB v2 (`frb-v2`) bindings.

#[cfg(feature = "c-abi")]
pub mod c_abi;
#[cfg(feature = "frb-v2")]
pub mod frb_api;
pub mod input_pipe;
pub mod ipc_client;
pub mod session;
pub mod surface;

#[cfg(feature = "c-abi")]
pub use c_abi::{
    zb_attach_surface, zb_ffi_attach_native_window, zb_ffi_detach_native_window,
    zb_ffi_disconnect_host, zb_ffi_get_session_metrics, zb_ffi_runtime_create,
    zb_ffi_runtime_destroy, zb_p2p_free_string, zb_p2p_identity_json, zb_p2p_poll_status_json,
    zb_p2p_prepare_json, zb_p2p_start_session_json, zb_p2p_stop_session, zb_push_input_packet,
    ZbCInputPacket, ZbCSessionMetrics, ZbFfiRuntimeHandle, ZB_C_INPUT_GAMEPAD, ZB_C_INPUT_KEY,
    ZB_C_INPUT_MOUSE_ABS, ZB_C_INPUT_MOUSE_BUTTON, ZB_C_INPUT_MOUSE_REL, ZB_C_INPUT_MOUSE_WHEEL,
    ZB_FFI_ERR_CONNECT_FAILED, ZB_FFI_ERR_INPUT_QUEUE_FULL, ZB_FFI_ERR_INVALID_ARG,
    ZB_FFI_ERR_INVALID_SURFACE, ZB_FFI_ERR_NULL_PTR, ZB_FFI_ERR_PANIC,
    ZB_FFI_ERR_SESSION_NOT_FOUND, ZB_FFI_OK,
};
pub use input_pipe::{
    create_session_input_pipe, decode_zb_input_entry, encode_zb_input_entry, input_event_to_zb,
    ClientInputSubsystem, SessionInputConsumer, SessionInputProducer, INPUT_EV_GAMEPAD,
    INPUT_EV_KEY, INPUT_EV_MOUSE_ABS, INPUT_EV_MOUSE_BTN, INPUT_EV_MOUSE_REL, INPUT_EV_MOUSE_WHEEL,
    INPUT_EV_RELEASE_ALL, INPUT_HEADER_FLAG_RELEASE_ALL, INPUT_SPSC_CAPACITY,
    MAX_INPUT_BATCH_ENTRIES,
};
pub use ipc_client::{
    default_ipc_endpoint_path, DaemonHostConfig, DaemonStatusSnapshot, DaemonTelemetrySnapshot,
    IpcClientError, LocalDaemonIpcClient, SessionDecisionAck, SessionDecisionPayload, UiDetachAck,
    UiDetachPayload, DEFAULT_UI_DETACH_DEADLINE_MS, IPC_FLAG_ACK, IPC_HEADER_BYTES,
    IPC_HOST_CONFIG_BYTES, IPC_PING_PAYLOAD_BYTES, IPC_SESSION_DECISION_BYTES,
    IPC_TELEMETRY_SNAPSHOT_BYTES, IPC_UI_DETACH_BYTES, MAX_IPC_PIN_BYTES,
};
pub use session::{
    classify_net_path, validate_and_resolve_config, ClientRuntimeConfig, ClientSessionInfo,
    ZbClientRuntime, DEFAULT_HANDSHAKE_PROBE_MS, TELEMETRY_TICK_INTERVAL_MS,
};
pub use surface::{
    NativeSurfaceKind, SurfaceBindingSnapshot, SurfaceHandleBinding, ZeroCopyFrameDescriptor,
    ZeroCopyPresentPipeline,
};
