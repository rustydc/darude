package android.support.customtabs;

import android.net.Uri;
import android.os.Bundle;

// Explicit offsets match android.support.customtabs.ICustomTabsCallback
// in androidx.browser:browser. Custom Tabs providers call back on this binder.
interface ICustomTabsCallback {
    void onNavigationEvent(int event, in Bundle extras) = 1;
    void extraCallback(String name, in Bundle args) = 2;
    void onMessageChannelReady(in Bundle extras) = 3;
    void onPostMessage(String message, in Bundle extras) = 4;
    void onRelationshipValidationResult(int relation, in Uri origin, boolean valid, in Bundle extras) = 5;
    Bundle extraCallbackWithResult(String name, in Bundle args) = 6;
    void onActivityResized(int height, int width, in Bundle extras) = 7;
    void onWarmupCompleted(in Bundle extras) = 8;
    void onActivityLayout(int left, int top, int right, int bottom, int state, in Bundle extras) = 9;
    void onMinimized(in Bundle extras) = 10;
    void onUnminimized(in Bundle extras) = 11;
}
