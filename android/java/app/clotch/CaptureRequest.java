package app.clotch;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Handler;
import android.os.Looper;

/**
 * The one Java class in the app.
 *
 * <p>MediaProjection screen capture needs the user to approve a system consent
 * dialog, and the approval arrives in {@code onActivityResult}. Neither
 * {@code android-activity} (the Rust glue) nor the plain {@code NativeActivity}
 * forwards that callback to native code, so the request has to be started and
 * caught on the Java side. Everything else - capture, encode, mux - is Rust.
 *
 * <p>The Activity this runs in is {@link ClotchActivity}, a four-line
 * {@code NativeActivity} subclass. Native code calls {@link #requestCapture}
 * and later polls {@link #takeResult}, which hands back the intent as an opaque
 * handle the Rust code turns into a {@code MediaProjection}.
 */
public final class CaptureRequest extends Activity {
    /** Request code is arbitrary but must be stable across the round trip. */
    public static final int REQUEST_CODE = 0x0C10;

    private static final Object LOCK = new Object();
    private static Intent sResult;
    private static int sResultCode = 0;
    private static boolean sPending = false;

    /**
     * Starts the system consent dialog.
     *
     * <p>Called from the native capture thread, so the activity start is
     * posted to the main looper: starting an activity from a non-UI thread
     * throws.
     *
     * @return true if a request was started, false if one was already pending
     *         or the service is unavailable
     */
    public static boolean requestCapture(final Activity activity) {
        if (activity == null) {
            return false;
        }
        final Context ctx = activity.getApplicationContext();
        final MediaProjectionManager mgr =
                (MediaProjectionManager) ctx.getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mgr == null) {
            return false;
        }
        synchronized (LOCK) {
            if (sPending) {
                return false;
            }
            sPending = true;
        }
        final Intent intent = mgr.createScreenCaptureIntent();
        new Handler(Looper.getMainLooper()).post(new Runnable() {
            @Override
            public void run() {
                try {
                    activity.startActivityForResult(intent, REQUEST_CODE);
                } catch (Throwable t) {
                    synchronized (LOCK) {
                        sPending = false;
                    }
                }
            }
        });
        return true;
    }

    /** Called by {@link ClotchActivity} when the consent dialog closes. */
    static void deliver(int resultCode, Intent data) {
        synchronized (LOCK) {
            sResultCode = resultCode;
            sResult = data;
            sPending = false;
        }
    }

    /**
     * Takes the pending result, if any.
     *
     * @return {@code [resultCode, intentOrNull]}, or null while still waiting
     */
    public static Object[] takeResult() {
        synchronized (LOCK) {
            if (sPending || (sResult == null && sResultCode == 0)) {
                return null;
            }
            Object[] out = new Object[] { sResultCode, sResult };
            sResult = null;
            sResultCode = 0;
            return out;
        }
    }

    /** Builds the projection from a stored result. UI thread only. */
    public static MediaProjection projectionFrom(Activity activity, int resultCode, Intent data) {
        if (activity == null || data == null || resultCode != Activity.RESULT_OK) {
            return null;
        }
        MediaProjectionManager mgr = (MediaProjectionManager) activity.getApplicationContext()
                .getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mgr == null) {
            return null;
        }
        return mgr.getMediaProjection(resultCode, data);
    }
}
