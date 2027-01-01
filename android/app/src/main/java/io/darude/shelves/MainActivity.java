package io.darude.shelves;

import android.app.AlertDialog;
import android.appwidget.AppWidgetManager;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.SharedPreferences;
import android.net.Uri;
import android.os.Bundle;
import android.text.InputType;
import android.view.inputmethod.EditorInfo;
import android.widget.EditText;
import android.widget.LinearLayout;
import org.json.JSONObject;

import java.util.List;

public final class MainActivity extends Screen {
    private int widget = AppWidgetManager.INVALID_APPWIDGET_ID;
    private boolean busy;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        Intent intent = getIntent();
        if (AppWidgetManager.ACTION_APPWIDGET_CONFIGURE.equals(intent.getAction())) {
            setResult(RESULT_CANCELED);
            widget = intent.getIntExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, AppWidgetManager.INVALID_APPWIDGET_ID);
        }
        if (Intent.ACTION_VIEW.equals(intent.getAction())) {
            Uri callback = intent.getData();
            intent.setData(null);
            if (callback != null) completeSignIn(callback);
        }
    }

    @Override protected void onStart() {
        super.onStart();
        render();
        if (busy) return;
        if (Shelves.signedIn(this)) refresh();
        else if (!Shelves.store(this).getAll().isEmpty())
            Shelves.IO.execute(() -> Shelves.refresh(getApplicationContext()));
    }

    private void render() {
        page(true);
        content.setFocusableInTouchMode(true);
        content.requestFocus();
        boolean configure = widget != AppWidgetManager.INVALID_APPWIDGET_ID;
        text(content, "DARUDE", 14, BLUE).setLetterSpacing(0.14f);
        if (busy) {
            text(content, "Signing in…", 26, INK);
            return;
        }
        if (!Shelves.signedIn(this)) {
            text(content, "Your shelves on Android", 28, INK);
            text(content, "Sign in once to choose from your own shelves and those shared with you.", 16, GRAY);
            text(content, "Darude server", 15, INK).setPadding(0, dp(24), 0, dp(4));
            EditText input = new EditText(this);
            input.setHint("darude.example.com");
            input.setSingleLine();
            input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
            input.setImeOptions(EditorInfo.IME_ACTION_GO);
            input.setOnEditorActionListener((v, action, event) -> {
                if (action != EditorInfo.IME_ACTION_GO) return false;
                startSignIn(input.getText().toString());
                return true;
            });
            content.addView(input);
            action(content, "Sign in to Darude", true, v -> startSignIn(input.getText().toString()));
            text(content, "You’ll continue in your browser. Your password stays there.", 14, GRAY)
                    .setPadding(0, dp(16), 0, 0);
            return;
        }

        SharedPreferences prefs = Shelves.store(this);
        text(content, configure ? "Choose a shelf" : "Your shelves", 30, INK);
        text(content, "@" + prefs.getString("handle", "") + " · " + prefs.getString("origin", ""), 14, GRAY);
        List<String> keys = Shelves.ids(this);
        if (keys.isEmpty()) {
            text(content, prefs.contains("order") ? "Create a named shelf in Darude or ask someone to share one with you."
                    : "Refresh to load your shelves.", 16, GRAY);
        } else {
            text(content, "Use a small widget as a folder, or resize it to open grains with one tap.", 16, GRAY);
        }
        for (String key : keys) {
            JSONObject shelf = Shelves.row(this, key);
            LinearLayout card = new LinearLayout(this);
            card.setOrientation(LinearLayout.VERTICAL);
            card.setPadding(dp(16), dp(16), dp(16), dp(16));
            card.setBackground(rounded(0xFFFFFFFF, 20));
            LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(-1, -2);
            params.topMargin = dp(12);
            content.addView(card, params);
            text(card, shelf.optString("name"), 21, INK);
            int count = Shelves.items(shelf).length();
            text(card, (shelf.optBoolean("owned") ? "Yours" : "Shared with you") + " · " +
                    count + (count == 1 ? " grain" : " grains"), 14, GRAY);
            if (configure) {
                action(card, "Use this shelf", true, v -> {
                    if (ShelfWidget.bind(this, widget, key)) {
                        setResult(RESULT_OK, new Intent().putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, widget));
                        finish();
                    } else notice("Choose a widget from your home screen again.");
                });
            } else {
                action(card, "Add to home screen", true, v -> {
                    if (!ShelfWidget.pin(this, key))
                        notice("Press and hold your home screen, choose Widgets, then Darude Shelves.");
                });
                action(card, "Open shelf", false, v -> startActivity(ShelfWidget.open(this, key, "")));
            }
        }
        action(content, "Refresh shelves", false, v -> refresh());
        if (!configure) action(content, "Sign out", false, v -> disconnect());
    }

    private void startSignIn(String address) {
        try {
            SignIn login = new SignIn(address);
            // Persist only the in-flight request across the trip to the browser.
            getSharedPreferences("login", MODE_PRIVATE).edit().clear()
                    .putString("origin", login.origin).putString("state", login.state)
                    .putString("verifier", login.verifier).putInt("widget", widget)
                    .putLong("until", System.currentTimeMillis() + 10 * 60 * 1000L).apply();
            startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(login.url()))
                    .addCategory(Intent.CATEGORY_BROWSABLE).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        } catch (IllegalArgumentException badAddress) {
            notice("Enter your Darude server name or HTTPS address.");
        } catch (ActivityNotFoundException noBrowser) {
            notice("Install a browser to sign in.");
        }
    }

    private void completeSignIn(Uri callback) {
        SharedPreferences request = getSharedPreferences("login", MODE_PRIVATE);
        if (Shelves.signedIn(this) || request.getLong("until", 0) < System.currentTimeMillis()
                || !SignIn.accepts(callback.toString(), request.getString("state", null))) {
            notice("Sign-in expired or canceled. Start again from Darude Shelves.");
            return;
        }
        String origin = request.getString("origin", "");
        String verifier = request.getString("verifier", "");
        String code = callback.getQueryParameter("code");
        widget = request.getInt("widget", AppWidgetManager.INVALID_APPWIDGET_ID);
        request.edit().clear().apply();
        busy = true;
        Shelves.IO.execute(() -> {
            String error = null;
            try {
                if (!Shelves.connect(getApplicationContext(), origin, verifier, code))
                    error = "Couldn’t load your shelves. Tap Refresh shelves to try again.";
            } catch (Shelves.Revoked expired) {
                error = "Sign-in expired. Please sign in again.";
            } catch (Exception unavailable) {
                error = "Couldn’t sign in. Check your server and connection.";
            }
            finishUpdate(error);
        });
    }

    private void refresh() {
        Shelves.IO.execute(() -> finishUpdate(Shelves.refresh(getApplicationContext())
                ? null : "Offline. Showing the last saved shelves."));
    }

    private void finishUpdate(String message) {
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()) return;
            busy = false;
            render();
            if (message != null) notice(message);
        });
    }

    private void disconnect() {
        new AlertDialog.Builder(this).setTitle("Sign out of Darude?")
                .setMessage("All shelf widgets and shortcuts on this phone will stop working.")
                .setNegativeButton("Cancel", null).setPositiveButton("Sign out", (dialog, i) ->
                        Shelves.IO.execute(() -> finishUpdate(Shelves.disconnect(getApplicationContext())
                                ? null : "Signed out locally. Disconnect this phone in Darude when online."))).show();
    }
}
