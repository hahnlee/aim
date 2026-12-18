package dev.aim.server;
import android.os.Binder;
import java.util.List;

public final class PackageShutdownJavaTest {
    private static final java.util.ArrayList<String> calls = new java.util.ArrayList<>();
    private static String failure;
    public static void step(String name) {
        calls.add(name);
        if (name.equals(failure)) throw new IllegalStateException(name);
    }
    public static void run() {
        var dynamic = new com.android.server.pm.dex.DynamicCodeLogger(null);
        var dex = new com.android.server.pm.dex.DexManager(null, null, dynamic);
        var shutdown = new com.android.server.pm.NativePackageShutdownBridge(
                new android.content.Context(), new com.android.server.pm.CompilerStats(), dex, dynamic);
        var bridge = new PackageBootstrapBridge();
        bridge.installPackageShutdownOwner(shutdown);
        try { bridge.installPackageShutdownOwner(shutdown); throw new AssertionError(); }
        catch (IllegalStateException expected) {}
        if (bridge.getPackageShutdownBridge() != shutdown) throw new AssertionError();
        for (int uid : new int[] {0, 2000, 10100}) {
            Binder.uid = uid;
            try { shutdown.writeStatisticsNow(); throw new AssertionError(); }
            catch (SecurityException expected) {}
        }
        if (!calls.isEmpty()) throw new AssertionError(calls);
        Binder.uid = 1000;
        android.crashrecovery.flags.Flags.refactored = false;
        shutdown.writeStatisticsNow();
        if (!calls.equals(List.of("compiler", "dex", "dynamic", "watchdog"))) throw new AssertionError(calls);
        calls.clear();
        int instances = com.android.server.PackageWatchdog.instances;
        android.crashrecovery.flags.Flags.refactored = true;
        shutdown.writeStatisticsNow();
        if (!calls.equals(List.of("compiler", "dex", "dynamic"))
                || instances != com.android.server.PackageWatchdog.instances) throw new AssertionError(calls);
        for (String stop : List.of("compiler", "dex", "dynamic")) {
            calls.clear(); failure = stop;
            try { shutdown.writeStatisticsNow(); throw new AssertionError(); }
            catch (IllegalStateException expected) { if (!expected.getMessage().equals(stop)) throw expected; }
            var expected = List.of("compiler", "dex", "dynamic");
            if (!calls.equals(expected.subList(0, expected.indexOf(stop) + 1))) throw new AssertionError(calls);
        }
        failure = null;
        android.crashrecovery.flags.Flags.refactored = false;
    }
}
