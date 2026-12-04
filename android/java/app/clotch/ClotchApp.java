package app.clotch;

import android.app.Application;

/**
 * Starts the engine as soon as the process exists.
 *
 * <p>The recorder, event reader and settings store are all built here rather
 * than in an Activity, because an Activity can be recreated at any time and the
 * engine must outlive that. Initialisation is fast (no capture is started), so
 * it is safe on the main thread.
 */
public class ClotchApp extends Application {
    @Override
    public void onCreate() {
        super.onCreate();
        String libDir = getApplicationInfo().nativeLibraryDir;
        // Any failure here leaves the UI usable but empty; the toast in Clips
        // reports it rather than crashing on launch.
        try {
            NativeBridge.nativeInit(libDir);
        } catch (Throwable t) {
            android.util.Log.e("Clotch", "engine init failed", t);
        }
    }
}
