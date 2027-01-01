package android.support.customtabs;

import android.support.customtabs.ICustomTabsCallback;

// AndroidX Browser Custom Tabs wire contract. These method IDs are offsets
// from FIRST_CALL_TRANSACTION, not declaration order. Only the two client
// calls required to establish a real session are included.
interface ICustomTabsService {
    boolean warmup(long flags) = 1;
    boolean newSession(ICustomTabsCallback callback) = 2;
}
