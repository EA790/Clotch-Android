package app.clotch;

import android.content.Intent;
import android.os.Bundle;

/**
 * The app's Activity.
 *
 * <p>Subclasses {@code NativeActivity} so the Rust side keeps its normal
 * {@code android_main} entry point, and adds only the one override that the
 * projection consent dialog needs. Without this, the result would be dropped:
 * {@code NativeActivity} does not forward {@code onActivityResult} to native
 * code and the Rust glue crate has no hook for it.
 */
public class ClotchActivity extends android.app.NativeActivity {
    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == CaptureRequest.REQUEST_CODE) {
            CaptureRequest.deliver(resultCode, data);
            return;
        }
        super.onActivityResult(requestCode, resultCode, data);
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
    }
}
