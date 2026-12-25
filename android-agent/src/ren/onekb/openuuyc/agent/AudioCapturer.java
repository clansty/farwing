package ren.onekb.openuuyc.agent;

import android.annotation.SuppressLint;
import android.annotation.TargetApi;
import android.content.AttributionSource;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioManager;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.Build;
import android.os.Looper;
import android.os.Parcel;
import android.os.Process;

import java.lang.ref.WeakReference;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;

/**
 * 采集系统内录音频（REMOTE_SUBMIX），输出 48kHz 双声道原始 PCM（优先 Float32 + 软限幅，回退 PCM16），
 * 直接交给 Rust 侧由 opusic-c 编码 Opus，规避各厂商 MediaCodec Opus 缺失或头格式差异。
 */
public final class AudioCapturer {
    public static final int SAMPLE_RATE = 48_000;
    public static final int CHANNELS = 2;
    public static final int BLOCK_FRAMES = 480; // 10ms @ 48kHz
    public static final int FMT_FLOAT32 = 1;
    public static final int FMT_PCM16 = 2;
    private static final float HEADROOM = 0.944f; // ~-0.5 dB

    public interface PcmListener {
        void onPcm(int sampleRate, int channels, int format, byte[] pcmBytes);
    }

    private final PcmListener listener;
    private volatile boolean running;
    private Thread thread;

    public AudioCapturer(PcmListener listener) {
        this.listener = listener;
    }

    public synchronized void start() {
        if (running) return;
        running = true;
        thread = new Thread(this::loop, "OpenUUYCAudioCap");
        thread.setDaemon(true);
        thread.start();
    }

    public synchronized void stop() {
        running = false;
        Thread t = thread;
        thread = null;
        if (t != null && t != Thread.currentThread()) {
            t.interrupt();
            try {
                t.join(500);
            } catch (InterruptedException ignored) {
            }
        }
    }

    @SuppressLint("MissingPermission")
    private void loop() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO);
        AudioRecord record = null;
        boolean isFloat = false;
        try {
            record = createRecord(AudioFormat.ENCODING_PCM_FLOAT);
            if (record != null) {
                isFloat = true;
            } else {
                record = createRecord(AudioFormat.ENCODING_PCM_16BIT);
            }
            if (record == null) {
                try {
                    record = createRecordVivoFallback();
                    isFloat = false;
                } catch (Throwable t) {
                    AgentMain.log("音频采集初始化失败: " + t.getMessage());
                    return;
                }
            }
            record.startRecording();
            AgentMain.log("音频采集已启动: " + (isFloat ? "float32" : "pcm16") + " 48kHz stereo");

            if (isFloat) {
                float[] floatBuf = new float[BLOCK_FRAMES * CHANNELS];
                byte[] outBytes = new byte[floatBuf.length * 4];
                ByteBuffer bb = ByteBuffer.wrap(outBytes).order(ByteOrder.LITTLE_ENDIAN);
                while (running && !Thread.currentThread().isInterrupted()) {
                    int filled = 0;
                    while (filled < floatBuf.length && running) {
                        int n = record.read(floatBuf, filled, floatBuf.length - filled, AudioRecord.READ_BLOCKING);
                        if (n <= 0) {
                            if (n < 0) throw new IllegalStateException("AudioRecord.read(float)=" + n);
                            break;
                        }
                        filled += n;
                    }
                    if (filled < floatBuf.length) continue;
                    bb.clear();
                    for (int i = 0; i < floatBuf.length; i++) {
                        float x = floatBuf[i] * HEADROOM;
                        if (x > 0.90f) {
                            x = 0.90f + 0.10f * (float) Math.tanh((x - 0.90f) / 0.10f);
                        } else if (x < -0.90f) {
                            x = -0.90f + 0.10f * (float) Math.tanh((x + 0.90f) / 0.10f);
                        }
                        if (x > 1.0f) x = 1.0f;
                        else if (x < -1.0f) x = -1.0f;
                        bb.putFloat(x);
                    }
                    listener.onPcm(SAMPLE_RATE, CHANNELS, FMT_FLOAT32, outBytes.clone());
                }
            } else {
                byte[] pcmBuf = new byte[BLOCK_FRAMES * CHANNELS * 2];
                while (running && !Thread.currentThread().isInterrupted()) {
                    int filled = 0;
                    while (filled < pcmBuf.length && running) {
                        int n = record.read(pcmBuf, filled, pcmBuf.length - filled);
                        if (n <= 0) {
                            if (n < 0) throw new IllegalStateException("AudioRecord.read(s16)=" + n);
                            break;
                        }
                        filled += n;
                    }
                    if (filled < pcmBuf.length) continue;
                    listener.onPcm(SAMPLE_RATE, CHANNELS, FMT_PCM16, pcmBuf.clone());
                }
            }
        } catch (Throwable t) {
            if (running) {
                AgentMain.log("音频采集停止: " + t.getMessage());
            }
        } finally {
            running = false;
            if (record != null) {
                try {
                    record.stop();
                } catch (Exception ignored) {
                }
                try {
                    record.release();
                } catch (Exception ignored) {
                }
            }
        }
    }

    @SuppressLint({"WrongConstant", "MissingPermission"})
    private static AudioRecord createRecord(int encoding) {
        try {
            int bytesPerFrame = CHANNELS * (encoding == AudioFormat.ENCODING_PCM_FLOAT ? 4 : 2);
            int minBuf = AudioRecord.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_IN_STEREO, encoding);
            if (minBuf <= 0) return null;
            int bufSize = Math.max(minBuf * 2, BLOCK_FRAMES * bytesPerFrame * 4);

            AudioRecord.Builder builder = new AudioRecord.Builder();
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                builder.setContext(FakeContext.get());
            }
            builder.setAudioSource(MediaRecorder.AudioSource.REMOTE_SUBMIX);
            builder.setAudioFormat(new AudioFormat.Builder()
                    .setEncoding(encoding)
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                    .build());
            builder.setBufferSizeInBytes(bufSize);
            AudioRecord rec = builder.build();
            if (rec.getState() == AudioRecord.STATE_INITIALIZED) {
                return rec;
            }
            rec.release();
        } catch (Throwable ignored) {
        }
        return null;
    }

    /**
     * 借鉴 Easycontrol/Scrcpy 对 Vivo 等 ROM 空指针的反射 native_setup 兜底（Android 11~16）。
     */
    @TargetApi(Build.VERSION_CODES.R)
    @SuppressLint("WrongConstant,MissingPermission,BlockedPrivateApi,SoonBlockedPrivateApi,DiscouragedPrivateApi")
    private static AudioRecord createRecordVivoFallback() throws Exception {
        int encoding = AudioFormat.ENCODING_PCM_16BIT;
        int channelMask = AudioFormat.CHANNEL_IN_LEFT | AudioFormat.CHANNEL_IN_RIGHT;
        int minBuf = Math.max(
                AudioRecord.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_IN_STEREO, encoding),
                BLOCK_FRAMES * CHANNELS * 2 * 4
        );

        Constructor<AudioRecord> ctor = AudioRecord.class.getDeclaredConstructor(long.class);
        ctor.setAccessible(true);
        AudioRecord rec = ctor.newInstance(0L);

        Field stateField = AudioRecord.class.getDeclaredField("mRecordingState");
        stateField.setAccessible(true);
        stateField.set(rec, AudioRecord.RECORDSTATE_STOPPED);

        Looper looper = Looper.myLooper();
        if (looper == null) looper = Looper.getMainLooper();
        Field looperField = AudioRecord.class.getDeclaredField("mInitializationLooper");
        looperField.setAccessible(true);
        looperField.set(rec, looper);

        AudioAttributes.Builder ab = new AudioAttributes.Builder();
        Method setPreset = AudioAttributes.Builder.class.getMethod("setInternalCapturePreset", int.class);
        setPreset.invoke(ab, MediaRecorder.AudioSource.REMOTE_SUBMIX);
        AudioAttributes attrs = ab.build();

        Field attrsField = AudioRecord.class.getDeclaredField("mAudioAttributes");
        attrsField.setAccessible(true);
        attrsField.set(rec, attrs);

        Method paramCheck = AudioRecord.class.getDeclaredMethod("audioParamCheck", int.class, int.class, int.class);
        paramCheck.setAccessible(true);
        paramCheck.invoke(rec, MediaRecorder.AudioSource.REMOTE_SUBMIX, SAMPLE_RATE, encoding);

        Field chCountField = AudioRecord.class.getDeclaredField("mChannelCount");
        chCountField.setAccessible(true);
        chCountField.set(rec, CHANNELS);

        Field chMaskField = AudioRecord.class.getDeclaredField("mChannelMask");
        chMaskField.setAccessible(true);
        chMaskField.set(rec, channelMask);

        Method buffCheck = AudioRecord.class.getDeclaredMethod("audioBuffSizeCheck", int.class);
        buffCheck.setAccessible(true);
        buffCheck.invoke(rec, minBuf);

        int[] sampleRateArray = new int[]{SAMPLE_RATE};
        int[] session = new int[]{AudioManager.AUDIO_SESSION_ID_GENERATE};
        int initResult;

        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) {
            Method nativeSetup = AudioRecord.class.getDeclaredMethod("native_setup",
                    Object.class, Object.class, int[].class, int.class, int.class,
                    int.class, int.class, int[].class, String.class, long.class);
            nativeSetup.setAccessible(true);
            initResult = (int) nativeSetup.invoke(rec, new WeakReference<>(rec), attrs, sampleRateArray,
                    channelMask, 0, rec.getAudioFormat(), minBuf, session, FakeContext.get().getOpPackageName(), 0L);
        } else {
            AttributionSource src = FakeContext.get().getAttributionSource();
            Method asScoped = AttributionSource.class.getDeclaredMethod("asScopedParcelState");
            asScoped.setAccessible(true);
            try (AutoCloseable scoped = (AutoCloseable) asScoped.invoke(src)) {
                Parcel parcel = (Parcel) scoped.getClass().getDeclaredMethod("getParcel").invoke(scoped);
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    Method nativeSetup = AudioRecord.class.getDeclaredMethod("native_setup",
                            Object.class, Object.class, int[].class, int.class, int.class,
                            int.class, int.class, int[].class, Parcel.class, long.class, int.class);
                    nativeSetup.setAccessible(true);
                    initResult = (int) nativeSetup.invoke(rec, new WeakReference<>(rec), attrs, sampleRateArray,
                            channelMask, 0, rec.getAudioFormat(), minBuf, session, parcel, 0L, 0);
                } else {
                    Method nativeSetup = AudioRecord.class.getDeclaredMethod("native_setup",
                            Object.class, Object.class, int[].class, int.class, int.class,
                            int.class, int.class, int[].class, Parcel.class, long.class, int.class, int.class);
                    nativeSetup.setAccessible(true);
                    initResult = (int) nativeSetup.invoke(rec, new WeakReference<>(rec), attrs, sampleRateArray,
                            channelMask, 0, rec.getAudioFormat(), minBuf, session, parcel, 0L, 0, 0);
                }
            }
        }
        if (initResult != AudioRecord.SUCCESS) {
            throw new RuntimeException("native_setup failed: " + initResult);
        }

        Field srField = AudioRecord.class.getDeclaredField("mSampleRate");
        srField.setAccessible(true);
        srField.set(rec, sampleRateArray[0]);

        Field sessField = AudioRecord.class.getDeclaredField("mSessionId");
        sessField.setAccessible(true);
        sessField.set(rec, session[0]);

        Field stField = AudioRecord.class.getDeclaredField("mState");
        stField.setAccessible(true);
        stField.set(rec, AudioRecord.STATE_INITIALIZED);
        return rec;
    }
}
