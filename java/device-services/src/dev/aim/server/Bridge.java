package dev.aim.server;

/** Authentication shared by the device's own Binder services. */
public final class Bridge {
    private Bridge() {}
    public static void enforceSystemUid() {
        if (android.os.Binder.getCallingUid() != android.os.Process.SYSTEM_UID)
            throw new SecurityException("the device's services serve the system uid only");
    }
}
