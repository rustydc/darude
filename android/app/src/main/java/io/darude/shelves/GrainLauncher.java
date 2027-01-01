package io.darude.shelves;

import android.content.ActivityNotFoundException;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.RemoteException;
import android.support.customtabs.ICustomTabsCallback;
import android.support.customtabs.ICustomTabsService;

// A single launch from a folder, expanded widget or pinned shortcut.
// The browser verifies the grain's Digital Asset Links and owns the UI
// decision. Never hide browser controls ourselves or send a launcher key.
final class GrainLauncher implements ServiceConnection {
    private static final String SERVICE = "android.support.customtabs.action.CustomTabsService";
    private static final String TRUSTED = "androidx.browser.trusted.category.TrustedWebActivities";
    private static final String SESSION = "android.support.customtabs.extra.SESSION";
    private static final String AS_TRUSTED = "android.support.customtabs.extra.LAUNCH_AS_TRUSTED_WEB_ACTIVITY";

    private final FolderActivity activity;
    private final Uri grain;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Runnable timeout = this::fallback;
    private boolean bound;
    private boolean done;

    GrainLauncher(FolderActivity activity, Uri grain) {
        this.activity = activity;
        this.grain = grain;
    }

    void start() {
        // Use the user's default browser, which also owns their login cookies.
        // Query a generic URL so an installed app link can't select a provider.
        PackageManager pm = activity.getPackageManager();
        Intent view = new Intent(Intent.ACTION_VIEW, Uri.parse("https://"))
                .addCategory(Intent.CATEGORY_BROWSABLE);
        ResolveInfo browser = pm.resolveActivity(view, PackageManager.MATCH_DEFAULT_ONLY);
        if (browser != null && browser.activityInfo != null) {
            Intent service = new Intent(SERVICE).setPackage(browser.activityInfo.packageName)
                    .addCategory(TRUSTED);
            try {
                if (pm.resolveService(service, 0) != null) {
                    // The category is a capability advertisement on the filter.
                    service.removeCategory(TRUSTED);
                    bound = activity.bindService(service, this, Context.BIND_AUTO_CREATE);
                }
            } catch (SecurityException unavailable) {
                // Browser unavailable or restricted by the user's work profile.
            }
        }
        if (bound) main.postDelayed(timeout, 4000);
        else fallback();
    }

    @Override public void onServiceConnected(ComponentName name, IBinder binder) {
        if (done) return;
        // Binder calls can block while a cold browser starts. The timeout,
        // lifecycle cleanup and final launch all run on the main thread.
        new Thread(() -> {
            ICustomTabsService service = ICustomTabsService.Stub.asInterface(binder);
            Session callback = new Session();
            try {
                service.warmup(0);
                if (service.newSession(callback)) {
                    main.post(() -> open(name.getPackageName(), callback));
                    return;
                }
            } catch (RemoteException | RuntimeException unavailable) {
                // Provider exited or doesn't support the advertised protocol.
            }
            main.post(this::fallback);
        }, "Darude browser session").start();
    }

    private Intent viewGrain() {
        return new Intent(Intent.ACTION_VIEW, grain).addCategory(Intent.CATEGORY_BROWSABLE)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
    }

    private void open(String browser, Session callback) {
        if (done || activity.isFinishing()) return;
        Bundle extras = new Bundle();
        extras.putBinder(SESSION, callback.asBinder());
        extras.putBoolean(AS_TRUSTED, true);
        try {
            activity.startActivity(viewGrain().setPackage(browser).putExtras(extras));
            done = true;
            main.removeCallbacks(timeout);
            activity.finish();
        } catch (ActivityNotFoundException | SecurityException unavailable) {
            fallback();
        }
    }

    private void fallback() {
        if (done || activity.isFinishing()) return;
        close();
        try {
            activity.startActivity(viewGrain());
        } catch (ActivityNotFoundException | SecurityException unavailable) {
            activity.notice("Install a browser to open this grain.");
        }
        activity.finish();
    }

    @Override public void onServiceDisconnected(ComponentName name) { fallback(); }
    @Override public void onBindingDied(ComponentName name) { fallback(); }
    @Override public void onNullBinding(ComponentName name) { fallback(); }

    void close() {
        done = true;
        main.removeCallbacks(timeout);
        if (bound) {
            activity.unbindService(this);
            bound = false;
        }
    }

    // A fresh callback binder identifies each Custom Tabs session. No
    // postMessage channel, URL prefetch or delegated notifications.
    private static final class Session extends ICustomTabsCallback.Stub {
        public void onNavigationEvent(int event, Bundle extras) {}
        public void extraCallback(String name, Bundle args) {}
        public Bundle extraCallbackWithResult(String name, Bundle args) { return null; }
        public void onMessageChannelReady(Bundle extras) {}
        public void onPostMessage(String message, Bundle extras) {}
        public void onRelationshipValidationResult(int relation, Uri origin, boolean valid, Bundle extras) {}
        public void onActivityResized(int height, int width, Bundle extras) {}
        public void onWarmupCompleted(Bundle extras) {}
        public void onActivityLayout(int l, int t, int r, int b, int state, Bundle extras) {}
        public void onMinimized(Bundle extras) {}
        public void onUnminimized(Bundle extras) {}
    }
}
