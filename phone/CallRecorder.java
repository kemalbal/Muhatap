// Muhatap call recorder: runs on the phone as the adb shell user (uid 2000).
// The shell holds CAPTURE_AUDIO_OUTPUT / CALL_AUDIO_INTERCEPTION, so it can record both sides of a call from the
// VOICE_UPLINK / VOICE_DOWNLINK sources. Recording starts when a call begins (audio mode IN_CALL) and stops when it ends.
// Files: /sdcard/Recordings/Muhatap/call_yyMMdd_HHmmss.wav  (Muhatap on the computer scans this folder)
//        while recording, call_<...>.up.raw and call_<...>.down.raw (16 kHz s16le mono) grow next to it.
//
// Start (from the computer):  adb shell "CLASSPATH=/data/local/tmp/muhatap.dex setsid nohup app_process / \
//                 --nice-name=muhatap_recorder_<tag> CallRecorder >>/data/local/tmp/muhatap_recorder.log 2>&1 &"
//                             (<tag>: the first 8 hex digits of this dex's SHA-256)
// Self-test:                  adb shell CLASSPATH=/data/local/tmp/muhatap.dex app_process / CallRecorder test
//
// Portions adapted from scrcpy (https://github.com/Genymobile/scrcpy): the FakeContext class (a context with the
// shell's identity that AudioRecord accepts) and prepare() (the ActivityThread / system context set-up), after
// scrcpy's FakeContext.java and Workarounds.java.
// Copyright (C) 2018 Genymobile, Copyright (C) 2018-2024 Romain Vimont. Licensed under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0); modified for Muhatap.
import android.content.AttributionSource;
import android.content.Context;
import android.content.ContextWrapper;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.IBinder;
import android.os.Looper;

import java.io.File;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.text.SimpleDateFormat;
import java.util.Date;
import java.util.Locale;

public class CallRecorder {
    static final String DIR = "/sdcard/Recordings/Muhatap";
    static final int MODE_IN_CALL = 2;
    static Object audioService;
    static Method getMode;
    static Context context;

    static void log(String s) {
        System.out.println(new SimpleDateFormat("yyyy-MM-dd HH:mm:ss", Locale.ROOT).format(new Date()) + " " + s);
        System.out.flush();
    }

    /** As in scrcpy: fakes the context and ActivityThread that AudioRecord wants, inside the shell process. */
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
            base = (Context) at.getMethod("getSystemContext").invoke(thread);
        } catch (Throwable t) {
            log("could not set up ActivityThread: " + t);
        }
        context = new FakeContext(base);
    }

    static void connectAudioService() throws Exception {
        IBinder b = (IBinder) Class.forName("android.os.ServiceManager").getMethod("getService", String.class)
                .invoke(null, "audio");
        audioService = Class.forName("android.media.IAudioService$Stub").getMethod("asInterface", IBinder.class)
                .invoke(null, b);
        getMode = audioService.getClass().getMethod("getMode");
    }

    static int audioMode() {
        try { return (Integer) getMode.invoke(audioService); } catch (Throwable t) { return -1; }
    }

    static AudioRecord open(int source, int hz) {
        int min = AudioRecord.getMinBufferSize(hz, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT);
        AudioFormat fmt = new AudioFormat.Builder().setEncoding(AudioFormat.ENCODING_PCM_16BIT).setSampleRate(hz)
                .setChannelMask(AudioFormat.CHANNEL_IN_MONO).build();
        try {
            AudioRecord r = new AudioRecord.Builder().setContext(context).setAudioSource(source).setAudioFormat(fmt)
                    .setBufferSizeInBytes(Math.max(min, hz)).build();
            if (r.getState() == AudioRecord.STATE_INITIALIZED) return r;
            r.release();
            log("Builder: could not initialise (source " + source + ", " + hz + " Hz)");
        } catch (Throwable t) {
            log("Builder error (source " + source + "): " + t);
        }
        try {
            AudioRecord r = new AudioRecord(source, hz, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT,
                    Math.max(min, hz));
            if (r.getState() == AudioRecord.STATE_INITIALIZED) return r;
            r.release();
            log("Legacy constructor: could not initialise (source " + source + ")");
        } catch (Throwable t) {
            log("Legacy constructor error (source " + source + "): " + t);
        }
        return null;
    }

    static void wavHeader(RandomAccessFile f, int hz, long data) throws IOException { wavHeader(f, hz, 1, data); }

    static void wavHeader(RandomAccessFile f, int hz, int channels, long data) throws IOException {
        f.seek(0);
        f.writeBytes("RIFF");
        f.writeInt(Integer.reverseBytes((int) (36 + data)));
        f.writeBytes("WAVEfmt ");
        f.writeInt(Integer.reverseBytes(16));
        f.writeShort(Short.reverseBytes((short) 1));
        f.writeShort(Short.reverseBytes((short) channels));
        f.writeInt(Integer.reverseBytes(hz));
        f.writeInt(Integer.reverseBytes(hz * 2 * channels));
        f.writeShort(Short.reverseBytes((short) (2 * channels)));
        f.writeShort(Short.reverseBytes((short) 16));
        f.writeBytes("data");
        f.writeInt(Integer.reverseBytes((int) data));
    }

    static volatile boolean stop;

    /** Reads one source into a raw file on its own thread; reports the peak level and byte count through the arrays. */
    static Thread readChannel(AudioRecord r, String file, int[] peak, long[] bytes) {
        Thread t = new Thread(() -> {
            byte[] buffer = new byte[6400];
            try (java.io.FileOutputStream o = new java.io.FileOutputStream(file)) {
                r.startRecording();
                while (!stop) {
                    int n = r.read(buffer, 0, buffer.length);
                    if (n > 0) {
                        o.write(buffer, 0, n);
                        bytes[0] += n;
                        for (int i = 0; i + 1 < n; i += 2) {
                            int v = Math.abs((short) ((buffer[i] & 0xff) | (buffer[i + 1] << 8)));
                            if (v > peak[0]) peak[0] = v;
                        }
                    } else if (n < 0) {
                        sleep(100);
                    }
                }
                r.stop();
            } catch (Throwable e) {
                log("channel error " + file + ": " + e);
            }
        });
        t.start();
        return t;
    }

    /** Left channel: the user (uplink), right channel: the other side (downlink). Returns false if it cannot be opened. */
    static boolean twoChannel() {
        int hz = 16000;
        AudioRecord up = open(MediaRecorder.AudioSource.VOICE_UPLINK, hz);
        AudioRecord down = up == null ? null : open(MediaRecorder.AudioSource.VOICE_DOWNLINK, hz);
        if (up == null || down == null) {
            if (up != null) up.release();
            log("could not open uplink and downlink together; falling back to a single channel");
            return false;
        }
        new File(DIR).mkdirs();
        String base = DIR + "/call_" + new SimpleDateFormat("yyMMdd_HHmmss", Locale.ROOT).format(new Date());
        int[] peakUp = {0}, peakDown = {0};
        long[] bytesUp = {0}, bytesDown = {0};
        stop = false;
        Thread tu = readChannel(up, base + ".up.raw", peakUp, bytesUp);
        Thread td = readChannel(down, base + ".down.raw", peakDown, bytesDown);
        log("two-channel recording started: " + base + ".wav");
        while (audioMode() == MODE_IN_CALL) sleep(1000);
        stop = true;
        try { tu.join(3000); td.join(3000); } catch (InterruptedException e) { /* ignore */ }
        up.release();
        down.release();
        // Merge the raw channels into a stereo WAV (the shorter one is padded with zeros).
        long samples = Math.max(bytesUp[0], bytesDown[0]) / 2;
        try (java.io.FileInputStream iu = new java.io.FileInputStream(base + ".up.raw");
             java.io.FileInputStream id = new java.io.FileInputStream(base + ".down.raw");
             RandomAccessFile f = new RandomAccessFile(base + ".wav", "rw")) {
            f.setLength(0);
            wavHeader(f, hz, 2, samples * 4);
            byte[] a = new byte[3200], b = new byte[3200], c = new byte[6400];
            for (long written = 0; written < samples; ) {
                java.util.Arrays.fill(a, (byte) 0);
                java.util.Arrays.fill(b, (byte) 0);
                int na = Math.max(0, iu.read(a)), nb = Math.max(0, id.read(b));
                int m = (int) Math.min(Math.max(na, nb) / 2, samples - written);
                if (m <= 0) break;
                for (int i = 0; i < m; i++) {
                    c[4 * i] = a[2 * i]; c[4 * i + 1] = a[2 * i + 1];
                    c[4 * i + 2] = b[2 * i]; c[4 * i + 3] = b[2 * i + 1];
                }
                f.write(c, 0, m * 4);
                written += m;
            }
        } catch (Throwable t) {
            log("merge error: " + t);
            return true;
        }
        new File(base + ".up.raw").delete();
        new File(base + ".down.raw").delete();
        log("two-channel recording finished: " + base + ".wav " + (samples / hz) + " s, user peak " + peakUp[0]
                + ", other side peak " + peakDown[0]);
        return true;
    }

    static void record() {
        if (!twoChannel()) singleChannel();
    }

    /** Records a single channel from VOICE_CALL for as long as the call lasts. */
    static void singleChannel() {
        int hz = 16000;
        AudioRecord r = open(MediaRecorder.AudioSource.VOICE_CALL, hz);
        if (r == null) { hz = 48000; r = open(MediaRecorder.AudioSource.VOICE_CALL, hz); }
        if (r == null) {
            log("could not open VOICE_CALL; waiting for the call to end");
            while (audioMode() == MODE_IN_CALL) sleep(1000);
            return;
        }
        new File(DIR).mkdirs();
        String name = DIR + "/call_" + new SimpleDateFormat("yyMMdd_HHmmss", Locale.ROOT).format(new Date()) + ".wav";
        long data = 0;
        int peak = 0;
        byte[] buffer = new byte[hz / 5 * 2];   // 0.2 s
        try (RandomAccessFile f = new RandomAccessFile(name, "rw")) {
            f.setLength(0);
            wavHeader(f, hz, 0);
            r.startRecording();
            log("recording started: " + name);
            long lastCheck = System.currentTimeMillis();
            while (true) {
                int n = r.read(buffer, 0, buffer.length);
                if (n > 0) {
                    f.write(buffer, 0, n);
                    data += n;
                    for (int i = 0; i + 1 < n; i += 2) {
                        int v = Math.abs((short) ((buffer[i] & 0xff) | (buffer[i + 1] << 8)));
                        if (v > peak) peak = v;
                    }
                } else if (n < 0) {
                    log("read error " + n);
                    sleep(200);
                }
                if (System.currentTimeMillis() - lastCheck > 1000) {
                    lastCheck = System.currentTimeMillis();
                    if (audioMode() != MODE_IN_CALL) break;
                }
            }
            r.stop();
            wavHeader(f, hz, data);
        } catch (Throwable t) {
            log("recording error: " + t);
        } finally {
            r.release();
        }
        log("recording finished: " + name + " " + (data / (hz * 2)) + " s, peak level " + peak
                + (peak == 0 ? " (SILENT: VOICE_CALL may be blocked)" : ""));
    }

    static void sleep(long ms) {
        try { Thread.sleep(ms); } catch (InterruptedException e) { /* ignore */ }
    }

    public static void main(String[] args) throws Exception {
        prepare();
        connectAudioService();
        if (args.length > 0 && args[0].equals("test")) {
            log("audio mode: " + audioMode());
            AudioRecord u = open(MediaRecorder.AudioSource.VOICE_UPLINK, 16000);
            AudioRecord d = open(MediaRecorder.AudioSource.VOICE_DOWNLINK, 16000);
            log("uplink: " + (u != null ? "opened" : "FAILED") + ", downlink (at the same time): "
                    + (d != null ? "opened" : "FAILED"));
            if (u != null && d != null) {
                u.startRecording(); d.startRecording();
                byte[] t1 = new byte[6400], t2 = new byte[6400];
                log("simultaneous read: uplink " + u.read(t1, 0, t1.length) + " bytes, downlink " + d.read(t2, 0, t2.length) + " bytes");
                u.stop(); d.stop();
            }
            if (u != null) u.release();
            if (d != null) d.release();
            for (int k : new int[]{MediaRecorder.AudioSource.VOICE_CALL, MediaRecorder.AudioSource.MIC}) {
                AudioRecord r = open(k, 16000);
                if (r == null) { log("source " + k + ": FAILED"); continue; }
                byte[] t = new byte[16000];
                r.startRecording();
                int n = r.read(t, 0, t.length);
                int peak = 0;
                for (int i = 0; i + 1 < Math.max(n, 0); i += 2)
                    peak = Math.max(peak, Math.abs((short) ((t[i] & 0xff) | (t[i + 1] << 8))));
                r.stop();
                r.release();
                log("source " + k + ": opened, " + n + " bytes read, peak level " + peak);
            }
            return;
        }
        log("Muhatap call recorder started (pid " + android.os.Process.myPid() + ")");
        while (true) {
            if (audioMode() == MODE_IN_CALL) record();
            sleep(1000);
        }
    }
}
