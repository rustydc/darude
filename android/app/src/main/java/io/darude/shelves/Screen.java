package io.darude.shelves;

import android.app.Activity;
import android.content.SharedPreferences;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.View;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

abstract class Screen extends Activity {
    static final int BLUE = 0xFF2257D6, INK = 0xFF182C4F, GRAY = 0xFF52627C;
    LinearLayout content;
    private ScrollView scroll;

    // Only the open shelf list or folder polls. Widget and shortcut launches
    // go straight to the browser. Background sync belongs to RefreshJob.
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Runnable poll = this::syncShelves;
    private boolean resumed;
    private boolean syncing;
    boolean offline;

    abstract boolean showsShelves();
    abstract void render();

    // A single sync may update the index, icons and multiple rows together.
    // Repaint once, and leave scroll position and input alone on unchanged data.
    private final Runnable redraw = () -> {
        if (!resumed || !showsShelves() || isFinishing()) return;
        int y = scroll == null ? 0 : scroll.getScrollY();
        render();
        if (y > 0 && Shelves.signedIn(this)) {
            ScrollView next = scroll;
            next.post(() -> next.scrollTo(0, y));
        }
    };

    private final SharedPreferences.OnSharedPreferenceChangeListener changed = (prefs, key) -> {
        if (key == null || key.startsWith("shelf:") || key.equals("order") || key.equals("icons")
                || key.equals("handle") || key.equals("token") || key.equals("listen")) {
            ui.removeCallbacks(redraw);
            ui.post(redraw);
        }
    };

    @Override protected void onResume() {
        super.onResume();
        resumed = true;
        if (showsShelves()) {
            Shelves.store(this).registerOnSharedPreferenceChangeListener(changed);
            redraw.run();
            syncShelves();
        }
    }

    @Override protected void onPause() {
        resumed = false;
        ui.removeCallbacks(poll);
        ui.removeCallbacks(redraw);
        Shelves.store(this).unregisterOnSharedPreferenceChangeListener(changed);
        super.onPause();
    }

    final void syncShelves() {
        if (!resumed || syncing || !showsShelves() || !Shelves.signedIn(this)) return;
        ui.removeCallbacks(poll);
        syncing = true;
        Shelves.IO.execute(() -> {
            boolean failed = !Shelves.refresh(getApplicationContext());
            ui.post(() -> {
                syncing = false;
                if (!resumed || !showsShelves() || !Shelves.signedIn(this)) return;
                if (offline != failed) {
                    offline = failed;
                    ui.removeCallbacks(redraw);
                    ui.post(redraw);
                }
                ui.postDelayed(poll, 30_000);
            });
        });
    }

    int dp(float value) { return Math.round(value * getResources().getDisplayMetrics().density); }

    GradientDrawable rounded(int color, int radius) {
        GradientDrawable background = new GradientDrawable();
        background.setCornerRadius(dp(radius));
        background.setColor(color);
        return background;
    }

    void page(boolean fullScreen) {
        scroll = new ScrollView(this);
        if (fullScreen) scroll.setBackgroundColor(0xFFF3F6FC);
        content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(dp(20), dp(24), dp(20), dp(18));
        scroll.addView(content);
        if (fullScreen && android.os.Build.VERSION.SDK_INT >= 35)
            scroll.setOnApplyWindowInsetsListener((v, insets) -> {
                android.graphics.Insets safe = insets.getInsets(android.view.WindowInsets.Type.systemBars()
                        | android.view.WindowInsets.Type.displayCutout() | android.view.WindowInsets.Type.ime());
                v.setPadding(safe.left, safe.top, safe.right, safe.bottom);
                return insets;
            });
        setContentView(scroll);
    }

    TextView text(LinearLayout parent, String title, int size, int color) {
        TextView label = new TextView(this);
        label.setText(title);
        label.setTextSize(size);
        label.setTextColor(color);
        label.setPadding(0, 0, 0, dp(8));
        if (size >= 18) label.setTypeface(Typeface.DEFAULT_BOLD);
        parent.addView(label);
        return label;
    }

    Button action(LinearLayout parent, String label, boolean primary, View.OnClickListener click) {
        Button button = new Button(this);
        button.setText(label);
        button.setTextSize(15);
        button.setAllCaps(false);
        button.setGravity(Gravity.CENTER);
        button.setTextColor(primary ? 0xFFFFFFFF : BLUE);
        button.setBackground(rounded(primary ? BLUE : 0xFFE8EFFE, 14));
        button.setMinHeight(dp(46));
        button.setOnClickListener(click);
        LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(-1, -2);
        params.topMargin = dp(8);
        parent.addView(button, params);
        return button;
    }

    void notice(String message) {
        Toast.makeText(this, message, Toast.LENGTH_LONG).show();
    }
}
