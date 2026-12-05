package app.clotch;

import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.Switch;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Clotch on a phone.
 *
 * <p>Three tabs over one engine: Clips (the library), Stats, Settings. The
 * record button is always at the bottom because it is the reason the app is on
 * the phone at all.
 *
 * <p>This is deliberately plain Android views rather than Compose: the APK is
 * built with javac + aapt2 and no Gradle, and Compose would mean migrating the
 * whole build. Views with a small helper in {@link Theme} keep that intact and
 * start faster than inflating a framework would.
 *
 * <p>Data comes from {@link NativeBridge} as JSON. Every screen re-reads on
 * show rather than caching, so a clip saved in the background appears the next
 * time the tab is opened.
 */
public class MainActivity extends Activity {

    private Theme theme;
    private int tab = 0;

    private LinearLayout root;
    private LinearLayout content;
    private TextView title;
    private TextView recordButton;

    // Pages live on one horizontal strip so a tab change is a slide rather than
    // a rebuild in place: the direction of travel is what tells you which way
    // you moved. `panes[i]` is the body of tab i and keeps its scroll position
    // while you are away from it.
    private FrameLayout viewport;
    private LinearLayout track;
    private final LinearLayout[] panes = new LinearLayout[3];
    private int paneWidth;

    // Floating nav: a rounded pill with a highlight that slides under the
    // active label, and a ball that rides above it and can be dragged.
    private FrameLayout navBar;
    private FrameLayout navPill;
    private View navLed;
    private View navBall;
    private final TextView[] navLabels = new TextView[3];

    // Settings' Discord card, kept so the status line can update in place.
    private TextView discordState;
    private TextView discordWhy;
    private View discordActions;
    private String lastDiscordLine = "Clotch presence unavailable";

    private final Handler poller = new Handler(Looper.getMainLooper());
    private final Runnable pollTask = new Runnable() {
        @Override
        public void run() {
            if (tab == 0) refreshClips(false);
            else if (tab == 2) refreshDiscordRow();
            poller.postDelayed(this, 4000);
        }
    };

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        theme = Theme.of(true);
        NativeBridge.nativeAttachActivity(this);

        View layout = buildShell();
        setContentView(layout);
        readTheme();
        showTab(0);
        attachPageSwipe();
    }

    /**
     * Horizontal swipe on a page body changes tab, the same gesture the ball
     * offers. Vertical drags are left to the ScrollView: claiming those would
     * make the clip list unscrollable, which is worse than a missed swipe.
     */
    private void attachPageSwipe() {
        final float[] down = new float[2];
        final boolean[] claimed = new boolean[1];

        viewport.setOnTouchListener((v, e) -> {
            switch (e.getActionMasked()) {
                case android.view.MotionEvent.ACTION_DOWN:
                    down[0] = e.getX();
                    down[1] = e.getY();
                    claimed[0] = false;
                    return false;
                case android.view.MotionEvent.ACTION_MOVE:
                    float dx = e.getX() - down[0];
                    float dy = e.getY() - down[1];
                    if (!claimed[0] && Math.abs(dx) > Theme.dp(this, 12)
                            && Math.abs(dx) > Math.abs(dy) * 1.4f) {
                        claimed[0] = true;
                        // Hand the rest of the gesture to the swipe, not the
                        // scrolling list underneath.
                        viewport.getParent().requestDisallowInterceptTouchEvent(true);
                    }
                    return claimed[0];
                case android.view.MotionEvent.ACTION_UP:
                    if (claimed[0]) {
                        float total = e.getX() - down[0];
                        if (Math.abs(total) > Theme.dp(this, 46)) {
                            showTab(total < 0 ? tab + 1 : tab - 1);
                        } else {
                            slideTo(tab, true);
                        }
                        claimed[0] = false;
                        return true;
                    }
                    return false;
                case android.view.MotionEvent.ACTION_CANCEL:
                    if (claimed[0]) {
                        claimed[0] = false;
                        slideTo(tab, true);
                        return true;
                    }
                    return false;
                default:
                    return false;
            }
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (NativeBridge.nativeAttachActivity(this)) readTheme();
        poller.postDelayed(pollTask, 1500);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == CaptureRequest.REQUEST_CODE) {
            CaptureRequest.deliver(resultCode, data);
            return;
        }
        super.onActivityResult(requestCode, resultCode, data);
    }

    @Override
    protected void onPause() {
        super.onPause();
        poller.removeCallbacks(pollTask);
    }

    // ------------------------------------------------------------------ shell

    private View buildShell() {
        root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(theme.bg);

        root.addView(buildHeader());

        // The track is three screen-widths wide; a translation picks a page.
        viewport = new FrameLayout(this);
        viewport.setClipChildren(true);
        track = new LinearLayout(this);
        track.setOrientation(LinearLayout.HORIZONTAL);
        viewport.addView(track, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        LinearLayout.LayoutParams vlp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f);
        root.addView(viewport, vlp);

        content = panes[0];

        root.addView(buildNav());
        return root;
    }

    private View buildHeader() {
        LinearLayout header = new LinearLayout(this);
        header.setOrientation(LinearLayout.HORIZONTAL);
        header.setGravity(Gravity.CENTER_VERTICAL);
        int pad = Theme.dp(this, 16);
        header.setPadding(pad, Theme.dp(this, 12), pad, Theme.dp(this, 8));

        title = theme.label(this, "Clips", 24, theme.text);
        title.setTypeface(null, android.graphics.Typeface.BOLD);
        header.addView(title, new LinearLayout.LayoutParams(0,
                ViewGroup.LayoutParams.WRAP_CONTENT, 1f));

        return header;
    }

    /**
     * The floating nav.
     *
     * <p>A rounded pill holds the three tabs and the record action, with a
     * highlight that slides under the selected label. Above it rides a ball
     * that can be dragged: where it is released decides the page, which makes
     * the control a position rather than just three coloured words.
     *
     * <p>The record action stays in the pill because it is available from
     * every page — it is the reason the app is on the phone.
     */
    private View buildNav() {
        navBar = new FrameLayout(this);
        // Room above the pill for the ball, so it never covers a label.
        navBar.setPadding(Theme.dp(this, 14), Theme.dp(this, 30),
                Theme.dp(this, 14), Theme.dp(this, 10));

        navPill = new FrameLayout(this);
        navPill.setBackground(theme.box(theme.surface, 28, theme.border, this));
        int pillPad = Theme.dp(this, 5);

        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(pillPad, pillPad, pillPad, pillPad);

        // The highlight sits behind the labels and is moved by navTo().
        navLed = new View(this);
        navLed.setBackground(theme.box(theme.accent, 24, 0, this));
        FrameLayout.LayoutParams ledLp = new FrameLayout.LayoutParams(0, 0);
        navPill.addView(navLed, ledLp);

        String[] names = {"Clips", "Stats", "Settings"};
        for (int i = 0; i < names.length; i++) {
            final int idx = i;
            TextView t = theme.label(this, names[i], 11.5f, theme.text3);
            t.setGravity(Gravity.CENTER);
            int ph = Theme.dp(this, 4);
            int pv = Theme.dp(this, 11);
            t.setPadding(ph, pv, ph, pv);
            t.setOnClickListener(v -> showTab(idx));
            row.addView(t, new LinearLayout.LayoutParams(0,
                    ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
            navLabels[i] = t;
        }

        recordButton = theme.label(this, "◉ Save clip", 11.5f, theme.text);
        recordButton.setTypeface(null, android.graphics.Typeface.BOLD);
        recordButton.setGravity(Gravity.CENTER);
        recordButton.setBackground(theme.box(theme.surface2, 22, 0, this));
        int rph = Theme.dp(this, 13), rpv = Theme.dp(this, 11);
        recordButton.setPadding(rph, rpv, rph, rpv);
        recordButton.setOnClickListener(v -> saveReplay());
        LinearLayout.LayoutParams rlp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        rlp.setMargins(Theme.dp(this, 4), 0, 0, 0);
        row.addView(recordButton, rlp);

        navPill.addView(row, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        // The ball. Drawn as a small circle with a dot, on the rail above the
        // pill; its left edge is set so its centre meets a tab's centre.
        navBall = new BallView(this);
        FrameLayout.LayoutParams blp = new FrameLayout.LayoutParams(
                Theme.dp(this, 26), Theme.dp(this, 26));
        blp.topMargin = 0;
        navBar.addView(navBall, blp);

        FrameLayout.LayoutParams plp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        plp.topMargin = Theme.dp(this, 24);
        navBar.addView(navPill, plp);

        navBall.setOnTouchListener(new NavDrag());

        navPill.post(() -> {
            // The first layout has real widths; place the highlight and ball.
            navTo(tab, false);
        });
        return navBar;
    }

    /** A filled circle with an accent dot: the thing that chooses the page. */
    static final class BallView extends View {
        private final android.graphics.Paint fill = new android.graphics.Paint(
                android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint dot = new android.graphics.Paint(
                android.graphics.Paint.ANTI_ALIAS_FLAG);

        BallView(android.content.Context ctx) {
            super(ctx);
            fill.setColor(android.graphics.Color.rgb(223, 227, 234));
            dot.setColor(android.graphics.Color.rgb(37, 99, 235));
            setLayerType(LAYER_TYPE_SOFTWARE, null);
        }

        @Override
        protected void onDraw(android.graphics.Canvas c) {
            float r = Math.min(getWidth(), getHeight()) / 2f;
            float cx = getWidth() / 2f, cy = getHeight() / 2f;
            fill.setShadowLayer(r * 0.22f, 0, r * 0.16f,
                    android.graphics.Color.argb(150, 0, 0, 0));
            c.drawCircle(cx, cy, r * 0.94f, fill);
            c.drawCircle(cx, cy, r * 0.28f, dot);
        }
    }

    /** Drag the ball along the rail; release picks the nearest tab. */
    private final class NavDrag implements View.OnTouchListener {
        private float startX;
        private float startLeft;
        private boolean dragging;

        @Override
        public boolean onTouch(View v, android.view.MotionEvent e) {
            switch (e.getActionMasked()) {
                case android.view.MotionEvent.ACTION_DOWN:
                    dragging = true;
                    startX = e.getRawX();
                    startLeft = v.getX();
                    return true;
                case android.view.MotionEvent.ACTION_MOVE:
                    if (!dragging) return false;
                    float max = navPill.getWidth() - v.getWidth();
                    float next = Math.max(0, Math.min(max, startLeft + (e.getRawX() - startX)));
                    v.setX(next);
                    return true;
                case android.view.MotionEvent.ACTION_UP:
                case android.view.MotionEvent.ACTION_CANCEL:
                    if (!dragging) return false;
                    dragging = false;
                    showTab(nearestTab(v.getX() + v.getWidth() / 2f));
                    return true;
                default:
                    return false;
            }
        }
    }

    private int nearestTab(float centreX) {
        float best = Float.MAX_VALUE;
        int idx = 0;
        for (int i = 0; i < navLabels.length; i++) {
            // Labels are pill-relative; the ball is a child of navBar.
            float c = navPill.getLeft() + navLabels[i].getX()
                    + navLabels[i].getWidth() / 2f;
            float d = Math.abs(c - centreX);
            if (d < best) {
                best = d;
                idx = i;
            }
        }
        return idx;
    }

    /** Moves the highlight and the ball to the tab they describe. */
    private void navTo(int idx, boolean animate) {
        TextView t = navLabels[idx];
        if (t == null || t.getWidth() == 0) return;

        // t sits inside the row, which is padded and fills the pill, so t's own
        // coordinates are already pill-relative. The ball is a sibling of the
        // pill, so it has to add the pill's left edge.
        float ledLeft = t.getX();

        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) navLed.getLayoutParams();
        lp.width = t.getWidth();
        lp.height = t.getHeight();
        lp.topMargin = 0;
        lp.leftMargin = 0;
        navLed.setLayoutParams(lp);

        float ballX = navPill.getLeft() + ledLeft + t.getWidth() / 2f
                - navBall.getWidth() / 2f;

        if (animate) {
            navLed.animate().x(ledLeft).y(t.getY()).setDuration(260).start();
            navBall.animate().x(ballX).setDuration(300).start();
        } else {
            navLed.setX(ledLeft);
            navLed.setY(t.getY());
            navBall.setX(ballX);
        }
    }

    private void showTab(int idx) {
        int from = tab;
        tab = idx;
        title.setText(idx == 0 ? "Clips" : idx == 1 ? "Stats" : "Settings");
        title.setAlpha(0f);
        title.animate().alpha(1f).setDuration(220).start();

        for (int i = 0; i < navLabels.length; i++) {
            TextView t = navLabels[i];
            if (t == null) continue;
            t.setTextColor(i == idx ? android.graphics.Color.WHITE : theme.text3);
            t.setTypeface(null, i == idx
                    ? android.graphics.Typeface.BOLD : android.graphics.Typeface.NORMAL);
        }
        navTo(idx, true);

        // Pages are built once and then slid past each other. Rebuilding on
        // every switch would throw away scroll position, and rebuilding while
        // the track is moving is what makes a slide look like a flicker.
        if (panes[idx] == null) {
            panes[idx] = new LinearLayout(this);
            panes[idx].setOrientation(LinearLayout.VERTICAL);
            // Fixed width, not weight: the track is three screens wide and each
            // pane has to stay exactly one screen wide whatever its siblings do.
            track.addView(panes[idx], new LinearLayout.LayoutParams(
                    paneWidthNow(), ViewGroup.LayoutParams.MATCH_PARENT));
        }
        content = panes[idx];

        // The Settings widgets are about to be detached; drop the stale
        // references so the poll tick cannot write into a dead view.
        discordState = null;
        discordWhy = null;
        discordActions = null;
        if (idx == 0) buildClips();
        else if (idx == 1) buildStats();
        else buildSettings();

        slideTo(idx, from != idx);
    }

    /** Viewport width, falling back to the display while layout is pending. */
    private int paneWidthNow() {
        int w = viewport.getWidth();
        if (w > 0) return w;
        return getResources().getDisplayMetrics().widthPixels;
    }

    /** Translates the track so pane {@code idx} fills the viewport. */
    private void slideTo(int idx, boolean animate) {
        viewport.post(() -> {
            paneWidth = viewport.getWidth();
            if (paneWidth <= 0) return;
            // Any pane created before the first layout used the display width;
            // bring them all onto the measured width so the maths stays exact.
            for (LinearLayout pane : panes) {
                if (pane == null) continue;
                ViewGroup.LayoutParams lp = pane.getLayoutParams();
                if (lp != null && lp.width != paneWidth) {
                    lp.width = paneWidth;
                    pane.setLayoutParams(lp);
                }
            }
            float target = -idx * (float) paneWidth;
            if (animate) {
                track.animate().translationX(target).setDuration(300).start();
            } else {
                track.setTranslationX(target);
            }
        });
    }

    // ------------------------------------------------------------------ clips

    private void buildClips() {
        ScrollView scroll = new ScrollView(this);
        LinearLayout list = new LinearLayout(this);
        list.setOrientation(LinearLayout.VERTICAL);
        int pad = Theme.dp(this, 12);
        list.setPadding(pad, pad, pad, pad);
        scroll.addView(list, new android.widget.FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        content.addView(scroll);
        refreshClips(true);
    }

    /** Re-reads the library and rebuilds the list. */
    private void refreshClips(boolean initial) {
        if (tab != 0) return;
        JSONArray clips;
        try {
            clips = new JSONArray(NativeBridge.nativeClipsJson());
        } catch (Exception e) {
            clips = new JSONArray();
        }
        View scroll = content.getChildAt(0);
        if (!(scroll instanceof ScrollView)) return;
        LinearLayout list = (LinearLayout) ((ScrollView) scroll).getChildAt(0);
        list.removeAllViews();

        if (clips.length() == 0) {
            TextView empty = theme.label(this, "No clips yet", 17, theme.text2);
            empty.setGravity(Gravity.CENTER);
            empty.setPadding(0, Theme.dp(this, 48), 0, Theme.dp(this, 6));
            list.addView(empty);
            TextView hint = theme.label(this,
                    "Play a game, then tap Save clip.", 13, theme.text3);
            hint.setGravity(Gravity.CENTER);
            list.addView(hint);
            return;
        }

        for (int i = 0; i < clips.length(); i++) {
            try {
                list.addView(clipRow(clips.getJSONObject(i)));
            } catch (Exception ignored) {
                // One malformed entry should not blank the list.
            }
        }
        if (!initial) Theme.fade(list, true);
    }

    private View clipRow(final JSONObject c) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setBackground(theme.box(theme.surface, 12, theme.border, this));
        int pad = Theme.dp(this, 12);
        row.setPadding(pad, pad, pad, pad);
        LinearLayout.LayoutParams rlp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        rlp.setMargins(0, 0, 0, Theme.dp(this, 8));
        row.setLayoutParams(rlp);

        // Thumbnail stand-in: the real frame extraction needs the editor, and a
        // play glyph is honest about being a button rather than a picture.
        TextView play = theme.label(this, "▶", 18, theme.text2);
        play.setGravity(Gravity.CENTER);
        play.setBackground(theme.box(theme.surface2, 9, 0, this));
        int s = Theme.dp(this, 62);
        row.addView(play, new LinearLayout.LayoutParams(s, s));

        LinearLayout mid = new LinearLayout(this);
        mid.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams mlp = new LinearLayout.LayoutParams(0,
                ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        mlp.setMargins(Theme.dp(this, 10), 0, 0, 0);
        row.addView(mid, mlp);

        TextView name = theme.label(this, c.optString("title"), 14, theme.text);
        name.setTypeface(null, android.graphics.Typeface.BOLD);
        name.setMaxLines(1);
        name.setEllipsize(android.text.TextUtils.TruncateAt.END);
        mid.addView(name);
        TextView meta = theme.label(this,
                pretty(c.optString("game")) + " · " + c.optString("date"), 12, theme.text3);
        meta.setMaxLines(1);
        meta.setEllipsize(android.text.TextUtils.TruncateAt.END);
        mid.addView(meta);

        TextView dur = theme.label(this, c.optString("duration"), 12, theme.text2);
        dur.setPadding(Theme.dp(this, 8), 0, Theme.dp(this, 4), 0);
        row.addView(dur);

        TextView del = theme.label(this, "✕", 15, theme.text3);
        del.setGravity(Gravity.CENTER);
        del.setPadding(Theme.dp(this, 8), Theme.dp(this, 6), Theme.dp(this, 4), Theme.dp(this, 6));
        del.setOnClickListener(v -> deleteClip(c, row));
        row.addView(del);

        play.setOnClickListener(v -> openClip(c));
        return row;
    }

    private void openClip(JSONObject c) {
        // The engine's file lives in app storage; a content URI is what other
        // players accept. Without AndroidX FileProvider the honest fallback is
        // the path itself, which still resolves for the system player on most
        // devices, so try that and report failure instead of throwing.
        String path = c.optString("path");
        if (path.isEmpty()) {
            toast("Clip path unavailable");
            return;
        }
        try {
            Intent i = new Intent(Intent.ACTION_VIEW);
            i.setDataAndType(Uri.parse("file://" + path), "video/mp4");
            i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
            startActivity(i);
        } catch (Exception e) {
            toast("No player for this clip");
        }
    }

    private void deleteClip(JSONObject c, View row) {
        new android.app.AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
                .setTitle("Delete clip?")
                .setMessage(c.optString("title"))
                .setNegativeButton("Keep", null)
                .setPositiveButton("Delete", (d, w) -> {
                    String res = NativeBridge.nativeDeleteClip(
                            c.optString("path"), c.optString("thumb"));
                    if (res.contains("error")) {
                        toast("Could not delete");
                    } else {
                        toast("Clip deleted");
                        refreshClips(false);
                    }
                })
                .show();
    }

    // ------------------------------------------------------------------ stats

    private void buildStats() {
        ScrollView scroll = new ScrollView(this);
        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        int pad = Theme.dp(this, 14);
        col.setPadding(pad, pad, pad, pad);
        // Wrap-content height matters: with MATCH_PARENT the column is
        // stretched to the viewport and rows past the fold are clipped with
        // nothing to scroll, so the Settings screen silently lost its tail.
        scroll.addView(col, new android.widget.FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        content.addView(scroll);

        JSONObject s;
        try {
            s = new JSONObject(NativeBridge.nativeStatsJson(30));
        } catch (Exception e) {
            s = new JSONObject();
        }

        col.addView(theme.section(this, "Last 30 days"));
        col.addView(tileRow(
                tile("Matches", s.optString("matches", "0")),
                tile("Win rate", Math.round(s.optDouble("winRate", 0)) + "%")));
        col.addView(tileRow(
                tile("Wins", s.optString("wins", "0")),
                tile("Losses", s.optString("losses", "0"))));
        col.addView(tileRow(
                tile("Kills", s.optString("kills", "0")),
                tile("Deaths", s.optString("deaths", "0"))));
        col.addView(tileRow(
                tile("K/D", String.format("%.2f", s.optDouble("kd", 0))),
                tile("Clips", s.optString("clips", "0"))));

        col.addView(theme.section(this, "By game"));
        JSONArray games = s.optJSONArray("games");
        if (games == null || games.length() == 0) {
            col.addView(theme.label(this, "No matches recorded yet.", 13, theme.text3));
            return;
        }
        for (int i = 0; i < games.length() && i < 12; i++) {
            try {
                JSONObject g = games.getJSONObject(i);
                LinearLayout row = new LinearLayout(this);
                row.setOrientation(LinearLayout.HORIZONTAL);
                row.setGravity(Gravity.CENTER_VERTICAL);
                row.setBackground(theme.box(theme.surface, 10, theme.border, this));
                int p = Theme.dp(this, 12);
                row.setPadding(p, p, p, p);
                LinearLayout.LayoutParams rlp = new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT);
                rlp.setMargins(0, 0, 0, Theme.dp(this, 6));
                row.setLayoutParams(rlp);

                row.addView(theme.label(this, pretty(g.optString("name")), 14, theme.text),
                        new LinearLayout.LayoutParams(0,
                                ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
                row.addView(theme.label(this, g.optString("matches") + " matches",
                        12, theme.text3));
                col.addView(row);
            } catch (Exception ignored) {
            }
        }
    }

    private View tile(String label, String value) {
        LinearLayout t = new LinearLayout(this);
        t.setOrientation(LinearLayout.VERTICAL);
        t.setBackground(theme.box(theme.surface, 10, theme.border, this));
        int p = Theme.dp(this, 12);
        t.setPadding(p, p, p, p);
        TextView v = theme.label(this, value, 22, theme.text);
        v.setTypeface(null, android.graphics.Typeface.BOLD);
        t.addView(v);
        t.addView(theme.label(this, label, 11, theme.text3));
        return t;
    }

    private View tileRow(View a, View b) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0,
                ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        lp.setMargins(0, 0, Theme.dp(this, 8), Theme.dp(this, 8));
        row.addView(a, lp);
        LinearLayout.LayoutParams rp = new LinearLayout.LayoutParams(0,
                ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        rp.setMargins(0, 0, 0, Theme.dp(this, 8));
        row.addView(b, rp);
        return row;
    }

    // --------------------------------------------------------------- settings

    private void buildSettings() {
        ScrollView scroll = new ScrollView(this);
        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        int pad = Theme.dp(this, 14);
        col.setPadding(pad, pad, pad, Theme.dp(this, 28));
        // Wrap-content height matters: with MATCH_PARENT the column is
        // stretched to the viewport and rows past the fold are clipped with
        // nothing to scroll, so the Settings screen silently lost its tail.
        scroll.addView(col, new android.widget.FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        content.addView(scroll);

        JSONObject s;
        try {
            s = new JSONObject(NativeBridge.nativeSettingsJson());
        } catch (Exception e) {
            s = new JSONObject();
        }

        col.addView(theme.section(this, "Recording"));
        col.addView(pillRow("Quality", "quality", new String[]{"Low", "Medium", "High", "Lossless"},
                s.optString("quality")));
        col.addView(pillRow("Frame rate", "fps", new String[]{"30", "60", "120"},
                s.optString("fps")));
        col.addView(pillRow("Audio", "audio",
                new String[]{"both", "game", "mic", "none"}, s.optString("audio")));
        col.addView(pillRow("Replay buffer", "bufferMins",
                new String[]{"1", "2", "5", "10"}, s.optString("bufferMins")));

        col.addView(theme.section(this, "Storage"));
        col.addView(infoRow("Library", s.optString("clipsDir")));
        col.addView(infoRow("Save to", "Movies/" + s.optString("publishFolder")));

        col.addView(theme.section(this, "Capture"));
        col.addView(toggleRow("Auto-detect highlights", "autoDetect",
                s.optBoolean("autoDetect")));
        col.addView(toggleRow("Separate audio tracks", "separateAudio",
                s.optBoolean("separateAudio")));
        col.addView(toggleRow("Mute microphone", "micMuted", s.optBoolean("micMuted")));

        col.addView(theme.section(this, "Discord"));
        col.addView(toggleRow("Show status on Discord", "discord",
                s.optBoolean("discord")));
        col.addView(discordStatusRow());

        col.addView(theme.section(this, "Appearance"));
        col.addView(toggleRow("Dark theme", "dark", theme.dark));

        TextView footer = theme.label(this, "Clotch for Android", 11, theme.text3);
        footer.setGravity(Gravity.CENTER);
        footer.setPadding(0, Theme.dp(this, 20), 0, 0);
        col.addView(footer);
    }

    private View pillRow(String label, final String key, final String[] options, String current) {
        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        col.setPadding(0, Theme.dp(this, 8), 0, Theme.dp(this, 8));
        col.addView(theme.label(this, label, 14, theme.text));

        HorizontalScrollView h = new HorizontalScrollView(this);
        h.setHorizontalScrollBarEnabled(false);
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setPadding(0, Theme.dp(this, 8), 0, 0);

        final java.util.List<TextView> pills = new java.util.ArrayList<>();
        for (final String opt : options) {
            final boolean active = opt.equalsIgnoreCase(current);
            TextView p = theme.pill(this, pretty(opt), active);
            pills.add(p);
            p.setOnClickListener(v -> {
                String res = NativeBridge.nativeSetSetting(key, opt);
                if (res.contains("error")) {
                    toast("Not saved");
                    return;
                }
                for (TextView other : pills) {
                    boolean on = other.getText().toString().equalsIgnoreCase(pretty(opt));
                    other.setTextColor(on ? android.graphics.Color.WHITE : theme.text2);
                    other.setBackground(on
                            ? theme.box(theme.accent, 16, 0, this)
                            : theme.box(android.graphics.Color.TRANSPARENT, 16, theme.border, this));
                }
            });
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
            lp.setMargins(0, 0, Theme.dp(this, 6), 0);
            row.addView(p, lp);
        }
        h.addView(row);
        col.addView(h);
        return col;
    }

    private View toggleRow(String label, final String key, boolean on) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        int p = Theme.dp(this, 4);
        row.setPadding(0, p, 0, p);
        row.addView(theme.label(this, label, 14, theme.text),
                new LinearLayout.LayoutParams(0,
                        ViewGroup.LayoutParams.WRAP_CONTENT, 1f));

        Switch sw = new Switch(this);
        sw.setChecked(on);
        sw.setOnCheckedChangeListener((b, checked) -> {
            String res = NativeBridge.nativeSetSetting(key, checked ? "1" : "0");
            if (res.contains("error")) {
                b.setChecked(!checked);
                toast("Not saved");
            } else if (key.equals("dark")) {
                theme = Theme.of(checked);
                readTheme();
            }
        });
        row.addView(sw);
        return row;
    }

    private View infoRow(String label, String value) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(0, Theme.dp(this, 6), 0, Theme.dp(this, 6));
        row.addView(theme.label(this, label, 14, theme.text),
                new LinearLayout.LayoutParams(0,
                        ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
        TextView v = theme.label(this, value, 12, theme.text3);
        v.setMaxLines(1);
        v.setEllipsize(android.text.TextUtils.TruncateAt.MIDDLE);
        row.addView(v);
        return row;
    }

    /**
     * The in-app presence readout.
     *
     * <p>Discord presence is a socket the app opens outward; when it cannot
     * connect there is nothing on Discord to look at, so the app has to say so
     * itself. This row shows either the live state or why it failed, and
     * "Share" puts the same line on the clipboard so the user can send it to
     * whoever needs to see it.
     */
    private View discordStatusRow() {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.VERTICAL);
        row.setPadding(0, Theme.dp(this, 6), 0, Theme.dp(this, 6));

        // Widgets are built once and then updated in place. Rebuilding the tab
        // to refresh would lose the scroll position, and the status is the one
        // thing on this screen that changes while the user watches it.
        discordState = theme.label(this, "", 12, theme.text3);
        discordState.setMaxLines(2);
        row.addView(discordState);

        discordWhy = theme.label(this,
                "Discord isn't reachable from this phone yet.", 11, theme.text3);
        discordWhy.setPadding(0, Theme.dp(this, 2), 0, Theme.dp(this, 6));
        row.addView(discordWhy);

        HorizontalScrollView h = new HorizontalScrollView(this);
        h.setHorizontalScrollBarEnabled(false);
        LinearLayout actions = new LinearLayout(this);
        actions.setOrientation(LinearLayout.HORIZONTAL);

        TextView retry = theme.pill(this, "Retry", false);
        retry.setOnClickListener(v -> {
            try {
                NativeBridge.nativeDiscordReconnect();
            } catch (Exception e) {
                toast("Could not reach Discord");
            }
            // The handshake runs in the background, so report the state that
            // is actually true now rather than guessing at the result.
            refreshDiscordRow();
        });
        actions.addView(retry);

        TextView share = theme.pill(this, "Share status", false);
        share.setOnClickListener(v -> {
            String text = lastDiscordLine
                    + " — Discord not connected in Clotch for Android";
            android.content.ClipboardManager cm =
                    (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            if (cm != null) {
                cm.setPrimaryClip(android.content.ClipData.newPlainText("Clotch status", text));
                toast("Status copied");
            }
        });
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.setMargins(Theme.dp(this, 6), 0, 0, 0);
        actions.addView(share, lp);

        h.addView(actions);
        discordActions = h;
        row.addView(h);

        refreshDiscordRow();
        return row;
    }

    /** Reads presence and updates the Settings card without rebuilding it. */
    private void refreshDiscordRow() {
        if (discordState == null) return;
        JSONObject status;
        try {
            status = new JSONObject(NativeBridge.nativeDiscordStatus());
        } catch (Exception e) {
            return;
        }

        boolean enabled = status.optBoolean("enabled", true);
        boolean connected = status.optBoolean("connected");
        String line = status.optString("line", "");
        lastDiscordLine = line;

        if (!enabled) {
            // Off by choice is not a failure, so it gets no alarm colour.
            discordState.setText("Presence is off");
            discordState.setTextColor(theme.text3);
            discordWhy.setVisibility(View.GONE);
            discordActions.setVisibility(View.GONE);
            return;
        }

        discordState.setText((connected ? "● " : "○ ") + line);
        discordState.setTextColor(connected ? theme.success : theme.text3);
        discordWhy.setVisibility(connected ? View.GONE : View.VISIBLE);
        discordActions.setVisibility(connected ? View.GONE : View.VISIBLE);
    }

    // ---------------------------------------------------------------- actions

    private void saveReplay() {
        NativeBridge.nativeSaveReplay();
        toast("Saving replay…");
        poller.postDelayed(() -> refreshClips(false), 1200);
    }

    /** Applies a theme change to the shell that already exists. */
    private void readTheme() {
        try {
            JSONObject s = new JSONObject(NativeBridge.nativeSettingsJson());
            theme = Theme.of(s.optBoolean("dark", true));
        } catch (Exception ignored) {
        }
        root.setBackgroundColor(theme.bg);
        title.setTextColor(theme.text);
        recordButton.setBackground(theme.box(theme.accent, 10, 0, this));
        showTab(tab);
    }

    private void toast(String s) {
        Toast.makeText(this, s, Toast.LENGTH_SHORT).show();
    }

    /** "damage_inc" -> "Damage Inc". */
    static String pretty(String raw) {
        if (raw == null) return "";
        StringBuilder out = new StringBuilder(raw.length());
        for (String w : raw.split("[_\\- ]")) {
            if (w.isEmpty()) continue;
            if (out.length() > 0) out.append(' ');
            out.append(Character.toUpperCase(w.charAt(0)));
            if (w.length() > 1) out.append(w.substring(1));
        }
        return out.toString();
    }
}
