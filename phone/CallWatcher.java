// Muhatap call watcher: runs on the phone as the adb shell user (uid 2000).
// The shell holds READ_PHONE_STATE and READ_CALL_LOG, so it receives the call state together with the number.
// Every event is one line on stdout; Muhatap on the computer reads these lines over adb:
//   READY                  listener registered
//   RINGING <number>       incoming call is ringing
//   OFFHOOK <number>       a call is active (incoming or outgoing; the number may be empty for outgoing calls)
//   IDLE                   call ended / no call
//   INFO <text>            diagnostic line
// Runs in the foreground: when the adb connection drops the process exits, so nothing stays behind on the phone.
// Start (from the computer):
//   adb shell CLASSPATH=/data/local/tmp/muhatap.dex app_process / --nice-name=muhatap_watcher_<host>_<tag> CallWatcher
// (<tag>: the first 8 hex digits of this dex's SHA-256, so a newer Muhatap replaces the helpers of an older one.)
//
// Track mode (`CallWatcher track`, detached like the recorder, `muhatap_calls_<tag>`, one per phone) keeps the call
// that is going on in /data/local/tmp/muhatap_call, one line:
//   <in|out> <start_ms> <answered_ms> <number>     answered_ms is 0 until answered (and for outgoing calls); the
//                                                  number may be empty
// and removes the file when the phone is idle. A watcher started in the middle of a call learns only the state: the
// system keeps the number of a ringing call only. Muhatap then reads this file once.
//   adb shell "CLASSPATH=/data/local/tmp/muhatap.dex setsid nohup app_process / --nice-name=muhatap_calls_<tag> \
//              CallWatcher track >>/data/local/tmp/muhatap_calls.log 2>&1 < /dev/null &"
//
// Portions adapted from scrcpy (https://github.com/Genymobile/scrcpy): the FakeContext class (a context with the
// shell's identity) and prepare() (the ActivityThread / system context set-up, with the ConfigurationController
// workaround for Samsung's CompatSandbox), after scrcpy's FakeContext.java and Workarounds.java.
// Copyright (C) 2018 Genymobile, Copyright (C) 2018-2024 Romain Vimont. Licensed under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0); modified for Muhatap.
import android.content.AttributionSource;
import android.content.Context;
import android.content.ContextWrapper;
import android.os.Looper;
import android.telephony.PhoneStateListener;
import android.telephony.TelephonyManager;

import java.io.BufferedReader;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStreamReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;

public class CallWatcher {
    static Context context;
    static volatile String lastNumber = "";

    static synchronized void emit(String s) {
        System.out.println(s);
        System.out.flush();
    }

    /** As in CallRecorder.java: builds the context the services expect, with the shell identity (com.android.shell, uid 2000). */
    static class FakeContext extends ContextWrapper {
        FakeContext(Context base) { super(base); }
        @Override public String getPackageName() { return "com.android.shell"; }
        @Override public String getOpPackageName() { return "com.android.shell"; }
        @Override public AttributionSource getAttributionSource() {
            return new AttributionSource.Builder(2000).setPackageName("com.android.shell").build();
        }
        @Override public Context getApplicationContext() { return this; }
        @Override public int getDeviceId() { return 0; }
    }

    static void prepare() {
        try { Looper.prepareMainLooper(); } catch (Throwable t) { /* already prepared */ }
        Context base = null;
        try {
            Class<?> at = Class.forName("android.app.ActivityThread");
            Constructor<?> c = at.getDeclaredConstructor();
            c.setAccessible(true);
            Object thread = c.newInstance();
            Field f = at.getDeclaredField("sCurrentActivityThread");
            f.setAccessible(true);
            f.set(null, thread);
            Field s = at.getDeclaredField("mSystemThread");
            s.setAccessible(true);
            s.setBoolean(thread, true);
            // As in scrcpy: Samsung's CompatSandbox wants a ConfigurationController inside getSystemContext.
            try {
                Class<?> cc = Class.forName("android.app.ConfigurationController");
                Constructor<?> ccy = cc.getDeclaredConstructor(Class.forName("android.app.ActivityThreadInternal"));
                ccy.setAccessible(true);
                Object controller = ccy.newInstance(thread);
                Field ccf = at.getDeclaredField("mConfigurationController");
                ccf.setAccessible(true);
                ccf.set(thread, controller);
                try {
                    Method setConfig = cc.getDeclaredMethod("setConfiguration", android.content.res.Configuration.class);
                    setConfig.setAccessible(true);
                    android.content.res.Configuration config = new android.content.res.Configuration();
                    config.setToDefaults();
                    setConfig.invoke(controller, config);
                } catch (Throwable t) { /* configuration is optional */ }
            } catch (Throwable t) {
                emit("INFO could not set up ConfigurationController: " + t);
            }
            base = (Context) at.getMethod("getSystemContext").invoke(thread);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            StackTraceElement[] trace = cause.getStackTrace();
            emit("INFO could not set up ActivityThread: " + cause
                    + (trace.length > 0 ? " @ " + trace[0] + (trace.length > 1 ? " < " + trace[1] : "") : ""));
        }
        context = new FakeContext(base);
    }

    /** Fallback when the listener reports an empty number: mCallIncomingNumber from the telephony.registry dump. */
    static String numberFromDump() {
        try {
            Process p = Runtime.getRuntime().exec(new String[]{"dumpsys", "telephony.registry"});
            try (BufferedReader r = new BufferedReader(new InputStreamReader(p.getInputStream()))) {
                String l;
                while ((l = r.readLine()) != null) {
                    l = l.trim();
                    if (l.startsWith("mCallIncomingNumber=") && l.length() > 20) return l.substring(20).trim();
                }
            }
        } catch (Throwable t) {
            emit("INFO could not read dump: " + t);
        }
        return "";
    }

    static String clean(String n) {
        return n == null ? "" : n.replaceAll("[^0-9+]", "");
    }

    /** Track mode: keeps the call that is going on in {@link #CALL_FILE} (format in the header). */
    static class Tracker extends PhoneStateListener {
        static final String CALL_FILE = "/data/local/tmp/muhatap_call";
        boolean first = true;
        // What the current call went through, and what is known of it.
        boolean ringing, offhook;
        String direction = "", number = "";
        long start, answered;

        Tracker() { super(Runnable::run); }

        @Override public synchronized void onCallStateChanged(int state, String reported) {
            String n = clean(reported);
            boolean joined = first;
            first = false;
            long now = System.currentTimeMillis();
            if (state == TelephonyManager.CALL_STATE_RINGING) {
                if (!ringing && !offhook) {
                    // A new incoming call (also when the tracker starts while it rings: the number is this call's).
                    direction = "in";
                    start = now;
                    answered = 0;
                    number = n.isEmpty() ? clean(numberFromDump()) : n;
                    save();
                }
                // Ringing during a call is a second call waiting: the file keeps the first one.
                ringing = true;
            } else if (state == TelephonyManager.CALL_STATE_OFFHOOK) {
                if (joined) {
                    // Started in the middle of a call: nothing is known of it, and an old file may be stale.
                    remove();
                } else if (!offhook) {
                    if (ringing) {
                        answered = now;
                        if (number.isEmpty()) number = n;
                    } else {
                        direction = "out";
                        start = now;
                        answered = 0;
                        number = n;
                    }
                    save();
                }
                offhook = true;
            } else {
                ringing = false;
                offhook = false;
                direction = "";
                number = "";
                remove();
            }
        }

        void save() {
            String line = direction + " " + start + " " + answered + " " + number + "\n";
            try {
                File tmp = new File(CALL_FILE + ".tmp");
                try (FileOutputStream out = new FileOutputStream(tmp)) {
                    out.write(line.getBytes("UTF-8"));
                }
                if (!tmp.renameTo(new File(CALL_FILE))) emit("INFO could not write " + CALL_FILE);
            } catch (Throwable t) {
                emit("INFO could not write " + CALL_FILE + ": " + t);
            }
        }

        void remove() {
            new File(CALL_FILE).delete();
        }
    }

    public static void main(String[] args) throws Exception {
        boolean track = args.length > 0 && args[0].equals("track");
        prepare();
        // The telephony service manager is not set up inside app_process; TelephonyManager.listen() crashes without it.
        try {
            Class.forName("android.telephony.TelephonyFrameworkInitializer")
                    .getMethod("setTelephonyServiceManager", Class.forName("android.os.TelephonyServiceManager"))
                    .invoke(null, Class.forName("android.os.TelephonyServiceManager").getDeclaredConstructor().newInstance());
        } catch (Throwable t) {
            emit("INFO could not set up TelephonyServiceManager: " + (t.getCause() != null ? t.getCause() : t));
        }
        Constructor<TelephonyManager> c = TelephonyManager.class.getDeclaredConstructor(Context.class);
        c.setAccessible(true);
        TelephonyManager tm = c.newInstance(context);
        PhoneStateListener listener = track ? new Tracker() : new PhoneStateListener(Runnable::run) {
            @Override public void onCallStateChanged(int state, String number) {
                String n = clean(number);
                if (state == TelephonyManager.CALL_STATE_RINGING) {
                    if (n.isEmpty()) n = clean(numberFromDump());
                    lastNumber = n;
                    emit("RINGING " + n);
                } else if (state == TelephonyManager.CALL_STATE_OFFHOOK) {
                    emit("OFFHOOK " + (n.isEmpty() ? lastNumber : n));
                } else {
                    lastNumber = "";
                    emit("IDLE");
                }
            }
        };
        tm.listen(listener, PhoneStateListener.LISTEN_CALL_STATE);
        emit("READY");
        Looper.loop();
    }
}
