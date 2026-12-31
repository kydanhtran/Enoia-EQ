#ifndef ENOIA_SHIM_H
#define ENOIA_SHIM_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// HAL Event kinds delivered to Rust
enum {
    ENOIA_HAL_DEFAULT_OUTPUT_CHANGED = 1,
    ENOIA_HAL_DEVICES_CHANGED = 2,
    ENOIA_HAL_DEVICE_DIED = 3,
    ENOIA_HAL_SAMPLE_RATE_CHANGED = 4,
    ENOIA_HAL_STREAMS_CHANGED = 5,
    ENOIA_HAL_OVERLOAD = 6,
    ENOIA_HAL_WILL_SLEEP = 7,
    ENOIA_HAL_DID_WAKE = 8,
    ENOIA_HAL_VOLUME_CHANGED = 9,
};

// C -> Rust callbacks
extern void enoia_rust_push_tap_audio(
    void *dsp_ctx,
    const float *in_l,
    const float *in_r,
    size_t in_stride,
    size_t frames,
    double tap_sr
);

extern void enoia_rust_render_output_audio(
    void *dsp_ctx,
    float *out_l,
    float *out_r,
    size_t frames,
    double out_sr
);

extern void enoia_rust_on_hal_event(uint32_t kind, uint32_t device_id);
extern void enoia_rust_on_ipc_message(const char *json_utf8);
extern void enoia_rust_on_tray_action(const char *action_utf8);
extern void enoia_rust_on_window_visibility(bool visible);
extern void enoia_rust_on_app_will_terminate(void);
// Start-up settings, read before the page has loaded. theme: 0 light, 1 dark, 2 auto.
typedef struct {
    bool popover;
    bool always_on_top;
    int32_t theme;
} EnoiaUiPrefs;
extern void enoia_rust_get_ui_prefs(EnoiaUiPrefs *out);
// Open at login. status: SMAppServiceStatus, or -1 when not running from an .app. error is NULL unless a change failed.
extern void enoia_rust_on_login_item(int32_t status, bool external, const char *error_utf8);
extern bool enoia_rust_get_asset(
    const char *path_utf8,
    const uint8_t **out_ptr,
    size_t *out_len,
    const char **out_mime
);

// Rust -> C Audio functions
char *enoia_audio_list_devices_json(void);
char *enoia_audio_get_default_output_uid(void);
int32_t enoia_audio_set_default_output_uid(const char *uid_utf8);
int32_t enoia_audio_set_device_volume(const char *uid_utf8, float volume);
int32_t enoia_audio_set_device_mute(const char *uid_utf8, bool muted);
bool enoia_audio_any_other_process_active(void);
void enoia_audio_register_global_listeners(void);
int32_t enoia_audio_start_session(
    const char *target_uid_utf8,
    void *dsp_ctx,
    double *out_sample_rate,
    uint32_t *out_target_device_id
);
void enoia_audio_stop_session(void);
// Quitting, main thread: ends the session and refuses new ones. Waits at most 2 s for a start or stop in progress.
void enoia_audio_shutdown(void);
void enoia_free_cstr(char *ptr);
void enoia_open_audio_capture_settings(void);

// Rust -> C UI & MenuBar functions
void enoia_ui_run(const char *app_title_utf8);
void enoia_ui_eval_js(const char *js_utf8);
void enoia_ui_show_window(void);
void enoia_ui_set_window_size(double width, double height, double min_width, double min_height);
void enoia_ui_update_tray(const char *tray_json_utf8);
// theme: 0 light, 1 dark, 2 auto (follows macOS). Sets the colour shown before the page paints.
void enoia_ui_set_theme(int32_t theme);
void enoia_ui_set_always_on_top(bool on);
// Drop-down window under the menu bar icon instead of the normal window. Both run on the main queue.
void enoia_ui_set_popover_mode(bool on);
void enoia_ui_hide_popover(void);
// Both run on a background queue and answer through enoia_rust_on_login_item.
void enoia_login_item_refresh(void);
void enoia_login_item_set(bool enabled);

#ifdef __cplusplus
}
#endif

#endif // ENOIA_SHIM_H
