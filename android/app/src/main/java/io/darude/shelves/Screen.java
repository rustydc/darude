package io.darude.shelves;

import android.app.Activity;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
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

    int dp(float value) { return Math.round(value * getResources().getDisplayMetrics().density); }

    GradientDrawable rounded(int color, int radius) {
        GradientDrawable background = new GradientDrawable();
        background.setCornerRadius(dp(radius));
        background.setColor(color);
        return background;
    }

    void page(boolean fullScreen) {
        ScrollView scroll = new ScrollView(this);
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
