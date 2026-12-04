package app.clotch;

/**
 * The only connection between the Android UI and the Rust engine.
 *
 * <p>Every method here is a thin wrapper over a JNI export in
 * {@code src/platform/android/jni_api.rs}. Strings cross the boundary as JSON:
 * clips, stats and settings are serialised by the same {@code serde} types the
 * desktop build uses, so both front ends agree on what a clip is.
 *
 * <p>Nothing in this class throws. A failure is reported as {@code {"error":…}}
 * so the UI can show a toast; a settings typo should never kill the activity.
 */
final class NativeBridge {
    static {
        System.loadLibrary("heavi");
    }

    private NativeBridge() {}

    /** Builds the runtime and recorder. Call once, from {@code Application}. */
    static native void nativeInit(String nativeLibDir);

    /** Hands the current Activity to Rust for projection and playback. */
    static native boolean nativeAttachActivity(android.app.Activity activity);

    /** All clips as a JSON array, newest first. */
    static native String nativeClipsJson();

    /** Absolute path of the library directory. */
    static native String nativeClipsDir();

    /** Stats summary for the last {@code days} days, as JSON. */
    static native String nativeStatsJson(int days);

    /** Current settings as a flat JSON object. */
    static native String nativeSettingsJson();

    /** Applies one setting. Returns {@code {"ok":true}} or {@code {"error":…}}. */
    static native String nativeSetSetting(String key, String value);

    /** Saves the replay buffer around the present moment. */
    static native void nativeSaveReplay();

    /** Toggles the microphone; returns the new muted state. */
    static native boolean nativeToggleMic();

    /** Deletes a clip and its thumbnail. Returns a JSON result. */
    static native String nativeDeleteClip(String path, String thumb);

    /**
     * What Discord would show, plus whether a handshake is live.
     *
     * <p>Returns {@code {enabled, connected, game, line}}. The UI renders
     * {@code line} so a failed connection is visible in the app instead of
     * silently doing nothing.
     */
    static native String nativeDiscordStatus();

    /** Re-tries the presence handshake. Returns the same shape as above. */
    static native String nativeDiscordReconnect();
}
