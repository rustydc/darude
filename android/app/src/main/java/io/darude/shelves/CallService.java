package io.darude.shelves;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Person;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.media.AudioAttributes;
import android.media.RingtoneManager;
import android.net.Uri;
import android.os.Build;
import android.os.IBinder;

import org.json.JSONObject;

import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

// A user-enabled foreground connection. No media, session cookies, phone
// permissions or external push service. Only one live invitation is displayed.
public final class CallService extends Service {
    private static final String LISTENER = "listener", CALLS = "calls";
    static final String ANSWER = "io.darude.shelves.ANSWER";
    private static final String STOP = "io.darude.shelves.STOP", DECLINE = "io.darude.shelves.DECLINE";
    private static final String PATH = "/api/launcher/calls";
    private static final int FLAGS = PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT;
    private static final int STATUS = 21, RING = 22;
    private static final ExecutorService RESPONSES = Executors.newSingleThreadExecutor();
    private Thread listener;
    private volatile boolean closed;
    private String displayed;

    static boolean start(Context context) {
        if (!Shelves.signedIn(context) || !Shelves.store(context).getBoolean("listen", false)) return false;
        try {
            NotificationManager manager = context.getSystemService(NotificationManager.class);
            if (!manager.areNotificationsEnabled()) return false;
            NotificationChannel calls = new NotificationChannel(CALLS, "Incoming calls",
                    NotificationManager.IMPORTANCE_HIGH);
            calls.setSound(RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE),
                    new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE).build());
            calls.enableVibration(true);
            manager.createNotificationChannel(calls);
            if (manager.getNotificationChannel(CALLS).getImportance() == NotificationManager.IMPORTANCE_NONE)
                return false;
            manager.createNotificationChannel(new NotificationChannel(LISTENER,
                    "Call connection", NotificationManager.IMPORTANCE_LOW));
            context.startForegroundService(new Intent(context, CallService.class));
            return true;
        } catch (IllegalStateException | SecurityException unavailable) {
            return false;
        }
    }

    static void disable(Context context) {
        Shelves.store(context).edit().remove("listen").apply();
        context.stopService(new Intent(context, CallService.class));
        clearRings(context);
    }

    private static void clearRings(Context context) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        for (android.service.notification.StatusBarNotification item : manager.getActiveNotifications())
            if (item.getId() == RING) manager.cancel(item.getTag(), RING);
    }

    @Override public IBinder onBind(Intent intent) { return null; }

    private Notification status(boolean online) {
        PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, MainActivity.class), FLAGS);
        PendingIntent stop = PendingIntent.getBroadcast(this, 0, new Intent(this, Actions.class).setAction(STOP), FLAGS);
        return new Notification.Builder(this, LISTENER).setSmallIcon(R.drawable.phone)
                .setContentTitle(online ? "Listening for calls" : "Connecting for calls…")
                .setOnlyAlertOnce(true).setOngoing(true).setContentIntent(open)
                .addAction(new Notification.Action.Builder(null, "Stop", stop).build()).build();
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (listener != null) return START_STICKY;
        SharedPreferences prefs = Shelves.store(this);
        if (!prefs.getBoolean("listen", false) || !Shelves.signedIn(this)) {
            stopSelf();
            return START_NOT_STICKY;
        }
        startForeground(STATUS, status(false));
        clearRings(this);
        String namespace = prefs.getString("namespace", "");
        String origin = prefs.getString("origin", "");
        String token = prefs.getString("token", "");
        listener = new Thread(() -> listen(namespace, origin, token), "Darude calls");
        listener.start();
        return START_STICKY;
    }

    @Override public synchronized void onDestroy() {
        closed = true;
        if (listener != null) listener.interrupt();
        clearRings(this);
        super.onDestroy();
    }

    private void listen(String namespace, String origin, String token) {
        int delay = 1000;
        String after = "";
        boolean online = false;
        while (!closed && current(this, namespace)) {
            try {
                String path = after.isEmpty() ? PATH : PATH + "?after=" + after;
                JSONObject reply = Shelves.request(origin, "GET", token, null, path, 28000);
                JSONObject call = reply.optJSONObject("call");
                String event = call == null ? "none" : call.getString("id");
                if (call != null && !SignIn.callId(event)) throw new IllegalArgumentException();
                synchronized (this) {
                    if (closed || !current(this, namespace)) return;
                    NotificationManager manager = getSystemService(NotificationManager.class);
                    if (!online) manager.notify(STATUS, status(true));
                    if (!event.equals(displayed)) {
                        if (displayed != null) manager.cancel(displayed, RING);
                        if (call != null) ring(manager, namespace, event, call);
                        displayed = event;
                    }
                }
                after = event;
                online = true;
                delay = 1000;
            } catch (Shelves.Revoked revoked) {
                Shelves.IO.execute(() -> {
                    if (namespace.equals(Shelves.store(this).getString("namespace", null))) Shelves.forget(this);
                });
                return;
            } catch (Exception offline) {
                synchronized (this) {
                    if (closed) return;
                    if (online) getSystemService(NotificationManager.class).notify(STATUS, status(false));
                }
                online = false;
                after = "";
                try { Thread.sleep(delay); } catch (InterruptedException stopped) { return; }
                delay = Math.min(30000, delay * 2);
            }
        }
    }

    private static boolean current(Context context, String namespace) {
        SharedPreferences prefs = Shelves.store(context);
        return prefs.getBoolean("listen", false) && namespace != null
                && namespace.equals(prefs.getString("namespace", null));
    }

    private void ring(NotificationManager manager, String namespace, String event, JSONObject call) {
        long remaining = Math.min(30000, call.optLong("remainingMs"));
        if (remaining <= 0) return;
        Uri key = new Uri.Builder().scheme("darudecall").authority(namespace).appendPath(event).build();
        PendingIntent answer = PendingIntent.getActivity(this, 0,
                new Intent(this, FolderActivity.class).setAction(ANSWER).setData(key), FLAGS);
        PendingIntent decline = PendingIntent.getBroadcast(this, 0,
                new Intent(this, Actions.class).setAction(DECLINE).setData(key), FLAGS);
        String name = call.optString("caller") + " · " + call.optString("grain");
        Notification redacted = new Notification.Builder(this, CALLS).setSmallIcon(R.drawable.phone)
                .setContentTitle("Incoming call").setCategory(Notification.CATEGORY_CALL).build();
        Notification.Builder builder = new Notification.Builder(this, CALLS).setSmallIcon(R.drawable.phone)
                .setContentTitle(name).setContentText("Incoming call").setCategory(Notification.CATEGORY_CALL)
                .setVisibility(Notification.VISIBILITY_PRIVATE).setPublicVersion(redacted)
                .setTimeoutAfter(remaining).setContentIntent(answer).setDeleteIntent(decline)
                .setOnlyAlertOnce(true);
        if (Build.VERSION.SDK_INT >= 31) {
            Person caller = new Person.Builder().setName(name).build();
            builder.setStyle(Notification.CallStyle.forIncomingCall(caller, decline, answer));
        } else {
            builder.addAction(new Notification.Action.Builder(null, "Decline", decline).build())
                   .addAction(new Notification.Action.Builder(null, "Answer", answer).build());
        }
        Notification notification = builder.build();
        notification.flags |= Notification.FLAG_INSISTENT;
        manager.notify(event, RING, notification);
    }

    // Answer goes directly to an unexported Activity. Android 12+ forbids
    // opening an Activity from a notification's broadcast receiver.
    static void answer(FolderActivity activity, Intent intent) {
        respond(activity.getApplicationContext(), intent.getData(), activity, null);
    }

    private static void respond(Context context, Uri key, FolderActivity activity,
                                BroadcastReceiver.PendingResult pending) {
        // A late tap on the previous call must not silence its replacement.
        context.getSystemService(NotificationManager.class).cancel(key.getLastPathSegment(), RING);
        RESPONSES.execute(() -> {
            String url = null;
            String namespace = key.getAuthority();
            String event = key.getLastPathSegment();
            try {
                SharedPreferences prefs = Shelves.store(context);
                String origin = prefs.getString("origin", "");
                String token = prefs.getString("token", "");
                if (SignIn.callId(event) && current(context, namespace)) {
                    JSONObject result = Shelves.request(origin, "POST", token, null, PATH + "/" + event, 6000);
                    String target = result.getString("url");
                    if (SignIn.call(origin, target)) url = target;
                }
            } catch (Exception unavailable) {
                // Expired, answered elsewhere, revoked or disconnected.
            } finally {
                if (pending != null) pending.finish();
            }
            if (activity == null) return;
            String target = url;
            activity.runOnUiThread(() -> {
                if (activity.isDestroyed() || activity.isFinishing()) return;
                if (target != null && current(context, namespace)) activity.openBrowser(target);
                else {
                    activity.notice("Call unavailable. Check the grain for active calls.");
                    activity.finish();
                }
            });
        });
    }

    public static final class Actions extends BroadcastReceiver {
        @Override public void onReceive(Context context, Intent intent) {
            if (STOP.equals(intent.getAction())) disable(context);
            else if (DECLINE.equals(intent.getAction())) respond(context.getApplicationContext(),
                    intent.getData(), null, goAsync());
            else start(context);
        }
    }
}
