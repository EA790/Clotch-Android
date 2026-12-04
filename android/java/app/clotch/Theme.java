package app.clotch;

import android.content.Context;
import android.graphics.Color;
import android.graphics.drawable.GradientDrawable;
import android.util.TypedValue;
import android.view.View;
import android.widget.TextView;

/**
 * The Clotch palette, in the one place Java can see it.
 *
 * <p>Values mirror {@code src/gui/theme.rs} exactly: same light and dark pairs,
 * same accent. Keeping them in one file means a colour change is one edit and
 * there is no drift between the two screens that happen to draw a card.
 *
 * <p>Density is handled by {@link #dp}: Android's dp is the desktop build's
 * "point", so a value copied from the egui layout keeps its physical size.
 */
final class Theme {
    boolean dark;

    int bg, surface, surface2, border, text, text2, text3;
    int accent, success, danger;

    static Theme of(boolean dark) {
        Theme t = new Theme();
        t.dark = dark;
        if (dark) {
            t.bg = Color.rgb(11, 11, 12);
            t.surface = Color.rgb(17, 17, 19);
            t.surface2 = Color.rgb(28, 28, 31);
            t.border = Color.rgb(31, 31, 35);
            t.text = Color.rgb(244, 244, 246);
            t.text2 = Color.rgb(156, 160, 171);
            t.text3 = Color.rgb(104, 108, 118);
            t.accent = Color.rgb(37, 99, 235);
            t.success = Color.rgb(34, 197, 94);
            t.danger = Color.rgb(228, 84, 72);
        } else {
            t.bg = Color.rgb(246, 245, 242);
            t.surface = Color.rgb(255, 255, 255);
            t.surface2 = Color.rgb(239, 237, 232);
            t.border = Color.rgb(226, 223, 216);
            t.text = Color.rgb(22, 22, 21);
            t.text2 = Color.rgb(107, 105, 99);
            t.text3 = Color.rgb(154, 151, 143);
            t.accent = Color.rgb(43, 92, 230);
            t.success = Color.rgb(22, 163, 74);
            t.danger = Color.rgb(194, 59, 42);
        }
        return t;
    }

    /** dp to pixels, rounded. */
    static int dp(Context ctx, float value) {
        return Math.round(TypedValue.applyDimension(
                TypedValue.COMPLEX_UNIT_DIP, value, ctx.getResources().getDisplayMetrics()));
    }

    /** A rounded filled rectangle, optionally stroked. */
    GradientDrawable box(int fill, float radiusDp, int stroke, Context ctx) {
        GradientDrawable d = new GradientDrawable();
        d.setShape(GradientDrawable.RECTANGLE);
        d.setColor(fill);
        d.setCornerRadius(dp(ctx, radiusDp));
        if (stroke != 0) {
            d.setStroke(Math.max(1, dp(ctx, 1)), stroke);
        }
        return d;
    }

    /** A pill with a centred label. */
    TextView pill(Context ctx, String label, boolean active) {
        TextView tv = new TextView(ctx);
        tv.setText(label);
        tv.setTextSize(13);
        tv.setGravity(android.view.Gravity.CENTER);
        tv.setTextColor(active ? Color.WHITE : text2);
        int padH = dp(ctx, 14);
        tv.setPadding(padH, dp(ctx, 7), padH, dp(ctx, 7));
        tv.setBackground(active
                ? box(accent, 16, 0, ctx)
                : box(Color.TRANSPARENT, 16, border, ctx));
        return tv;
    }

    /** Standard body text at a given size and colour. */
    TextView label(Context ctx, String s, float sizeSp, int colour) {
        TextView tv = new TextView(ctx);
        tv.setText(s);
        tv.setTextSize(sizeSp);
        tv.setTextColor(colour);
        return tv;
    }

    /** A section heading: small, uppercase, muted. */
    TextView section(Context ctx, String s) {
        TextView tv = label(ctx, s.toUpperCase(), 11, text3);
        tv.setTypeface(null, android.graphics.Typeface.BOLD);
        tv.setLetterSpacing(0.06f);
        tv.setPadding(0, dp(ctx, 14), 0, dp(ctx, 6));
        return tv;
    }

    static void fade(View v, boolean in) {
        v.animate().alpha(in ? 1f : 0f).setDuration(140).start();
    }
}
