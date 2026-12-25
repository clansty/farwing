package ren.onekb.openuuyc.agent;

import android.annotation.SuppressLint;
import android.content.ClipData;
import android.content.Context;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.net.wifi.WifiManager;
import android.os.Binder;
import android.os.Build;
import android.os.IBinder;
import android.os.IInterface;
import android.os.Looper;
import android.os.Parcel;
import android.os.PowerManager;
import android.os.Process;
import android.os.SystemClock;
import android.view.KeyEvent;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.BufferedReader;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;

/**
 * OpenUUYC Android 采集/编码/注入代理（app_process 启动，默认 UID 2000 shell）。
 * 与 Rust 主进程经抽象命名空间 Unix Domain Socket 双向二进制帧通信：
 *   [4B big-endian payload_len][1B type][payload]
 */
@SuppressLint("PrivateApi")
public final class AgentMain {
    // Agent -> Rust
    private static final int EVT_DISPLAY_INFO = 0x01;
    private static final int EVT_VIDEO_FRAME = 0x02;
    private static final int EVT_AUDIO_PCM = 0x03;
    private static final int EVT_CLIPBOARD_TEXT = 0x04;
    private static final int EVT_STATUS = 0x05;

    // Rust -> Agent
    private static final int CMD_START_VIDEO = 0x10;
    private static final int CMD_STOP_VIDEO = 0x11;
    private static final int CMD_SET_BITRATE = 0x12;
    private static final int CMD_REQUEST_KEYFRAME = 0x13;
    private static final int CMD_START_AUDIO = 0x14;
    private static final int CMD_STOP_AUDIO = 0x15;
    private static final int CMD_TOUCH_FRAME = 0x16;
    private static final int CMD_KEY_EVENT = 0x17;
    private static final int CMD_TEXT_COMMIT = 0x18;
    private static final int CMD_MOUSE_EVENT = 0x19;
    private static final int CMD_SET_CLIPBOARD = 0x1A;
    private static final int CMD_SET_SCREEN_POWER = 0x1B;
    private static final int CMD_WAKE_SCREEN = 0x1C;
    private static final int CMD_SET_KEEP_AWAKE = 0x1D;
    private static final int CMD_PING = 0x1E;

    private static final String SCREEN_TIMEOUT_BACKUP = "/data/adb/openuuyc/.orig_screen_timeout";

    private static final Object writeLock = new Object();
    private static DataOutputStream outStream;

    private static Object displayManagerGlobal;
    private static IInterface windowManager;
    private static IInterface clipboardManager;
    private static IInterface powerManagerService;
    private static Method userActivityMethod;
    private static Method isInteractiveMethod;

    private static PowerManager.WakeLock wakeLock;
    private static WifiManager.WifiLock wifiLock;

    private static VideoEncoder videoEncoder;
    private static AudioCapturer audioCapturer;
    private static InputInjector inputInjector;

    private static volatile int displayW = 1080;
    private static volatile int displayH = 2400;
    private static volatile int displayRotation = 0;
    private static volatile int displayLayerStack = 0;
    private static volatile int displayFps = 60;
    private static volatile int hwCaps = 1;
    private static volatile boolean screenOffByUs = false;
    private static volatile boolean videoStreamingActive = false;
    private static volatile boolean keepAwakeEnabled = true;
    private static volatile String lastClipText = "";

    public static void main(String[] args) {
        if (args.length < 1) {
            System.err.println("Usage: AgentMain <abstract_uds_name>");
            System.exit(2);
        }
        String udsName = args[0];
        bypassHiddenApi();
        if (Looper.myLooper() == null) {
            Looper.prepareMainLooper();
        }

        try {
            initSystemContextAndServices();
            SurfaceControlWrapper.init();
            hwCaps = VideoEncoder.detectHardwareCaps();
            refreshDisplayInfo();

            inputInjector = new InputInjector(AgentMain::setClipboardText);
            videoEncoder = new VideoEncoder(AgentMain::sendVideoFrame);
            audioCapturer = new AudioCapturer(AgentMain::sendAudioPcm);

            registerRotationWatcher();
            registerClipboardListener();

            LocalSocket socket = new LocalSocket();
            socket.connect(new LocalSocketAddress(udsName, LocalSocketAddress.Namespace.ABSTRACT));
            DataInputStream in = new DataInputStream(new BufferedInputStream(socket.getInputStream(), 64 * 1024));
            outStream = new DataOutputStream(new BufferedOutputStream(socket.getOutputStream(), 256 * 1024));

            Runtime.getRuntime().addShutdownHook(new Thread(AgentMain::cleanup, "OpenUUYCShutdown"));

            sendDisplayInfo();
            sendStatus("{\"uid\":" + Process.myUid() + ",\"pid\":" + Process.myPid() + ",\"ready\":true}");
            log("Agent 已连接 @" + udsName + " uid=" + Process.myUid() + " pid=" + Process.myPid()
                    + " " + displayW + "x" + displayH + "@" + displayFps + " caps=" + hwCaps);

            setKeepAwake(true);

            // 仅在推流或我们关闭物理屏背光期间发送 userActivity，避免日常待机永久亮屏
            Thread keepAliveThread = new Thread(() -> {
                while (!Thread.currentThread().isInterrupted()) {
                    try {
                        Thread.sleep(8_000);
                        if (videoStreamingActive || screenOffByUs) {
                            pokeUserActivity();
                        }
                    } catch (InterruptedException e) {
                        break;
                    }
                }
            }, "OpenUUYCKeepAlive");
            keepAliveThread.setDaemon(true);
            keepAliveThread.start();

            readLoop(in);
        } catch (Throwable t) {
            log("Agent 致命错误: " + t);
            t.printStackTrace();
            cleanup();
            System.exit(1);
        } finally {
            cleanup();
        }
    }

    private static void bypassHiddenApi() {
        try {
            Class<?> vmRuntime = Class.forName("dalvik.system.VMRuntime");
            Object rt = vmRuntime.getDeclaredMethod("getRuntime").invoke(null);
            vmRuntime.getDeclaredMethod("setHiddenApiExemptions", String[].class)
                    .invoke(rt, (Object) new String[]{"L"});
        } catch (Throwable ignored) {
        }
    }

    private static void initSystemContextAndServices() throws Exception {
        try {
            Class<?> at = Class.forName("android.app.ActivityThread");
            Object sysMain = at.getDeclaredMethod("systemMain").invoke(null);
            Context sysCtx = (Context) at.getDeclaredMethod("getSystemContext").invoke(sysMain);
            Context ctx = sysCtx;
            if (Process.myUid() == Process.SHELL_UID) {
                try {
                    ctx = sysCtx.createPackageContext("com.android.shell", Context.CONTEXT_IGNORE_SECURITY);
                } catch (Throwable ignored) {
                }
            }
            FakeContext.get().attachSystemContext(ctx);
            initLocks(ctx);
        } catch (Throwable t) {
            log("系统 Context 初始化降级: " + t.getMessage());
        }

        Method getService = Class.forName("android.os.ServiceManager").getDeclaredMethod("getService", String.class);
        displayManagerGlobal = Class.forName("android.hardware.display.DisplayManagerGlobal")
                .getDeclaredMethod("getInstance").invoke(null);
        windowManager = asInterface(getService, "window", "android.view.IWindowManager");
        clipboardManager = asInterface(getService, "clipboard", "android.content.IClipboard");
        powerManagerService = asInterface(getService, "power", "android.os.IPowerManager");

        if (powerManagerService != null) {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    userActivityMethod = powerManagerService.getClass().getMethod(
                            "userActivity", int.class, long.class, int.class, int.class);
                } else {
                    userActivityMethod = powerManagerService.getClass().getMethod(
                            "userActivity", long.class, int.class, int.class);
                }
            } catch (Exception ignored) {
            }
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    isInteractiveMethod = powerManagerService.getClass().getMethod("isDisplayInteractive", int.class);
                } else {
                    isInteractiveMethod = powerManagerService.getClass().getMethod("isInteractive");
                }
            } catch (Exception ignored) {
            }
        }
    }

    private static void initLocks(Context ctx) {
        try {
            PowerManager pm = (PowerManager) ctx.getSystemService(Context.POWER_SERVICE);
            if (pm != null) {
                wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "openuuyc:agent_keepalive");
                wakeLock.setReferenceCounted(false);
            }
        } catch (Throwable ignored) {
        }
        try {
            WifiManager wm = (WifiManager) ctx.getSystemService(Context.WIFI_SERVICE);
            if (wm != null) {
                int mode = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
                        ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                        : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
                wifiLock = wm.createWifiLock(mode, "openuuyc:agent_wifilock");
                wifiLock.setReferenceCounted(false);
            }
        } catch (Throwable ignored) {
        }
    }

    private static void setKeepAwake(boolean enabled) {
        keepAwakeEnabled = enabled;
        try {
            // 待机保活只持有 PARTIAL_WAKE_LOCK 与 WifiLock，允许屏幕正常锁屏熄屏，
            // 仅在远程推流期间临时延长系统息屏时间。
            if (enabled) {
                if (wakeLock != null && !wakeLock.isHeld()) wakeLock.acquire();
                if (wifiLock != null && !wifiLock.isHeld()) wifiLock.acquire();
            } else {
                if (wakeLock != null && wakeLock.isHeld()) wakeLock.release();
                if (wifiLock != null && wifiLock.isHeld()) wifiLock.release();
            }
        } catch (Throwable ignored) {
        }
    }

    private static IInterface asInterface(Method getService, String name, String type) {
        try {
            IBinder binder = (IBinder) getService.invoke(null, name);
            if (binder == null) return null;
            Method asIface = Class.forName(type + "$Stub").getMethod("asInterface", IBinder.class);
            return (IInterface) asIface.invoke(null, binder);
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static void refreshDisplayInfo() {
        try {
            Object info = displayManagerGlobal.getClass().getMethod("getDisplayInfo", int.class)
                    .invoke(displayManagerGlobal, 0);
            if (info != null) {
                Class<?> cls = info.getClass();
                displayW = cls.getDeclaredField("logicalWidth").getInt(info);
                displayH = cls.getDeclaredField("logicalHeight").getInt(info);
                displayRotation = cls.getDeclaredField("rotation").getInt(info);
                displayLayerStack = cls.getDeclaredField("layerStack").getInt(info);
                try {
                    float refresh = cls.getDeclaredMethod("getRefreshRate").invoke(info) instanceof Float
                            ? (Float) cls.getDeclaredMethod("getRefreshRate").invoke(info) : 60f;
                    if (refresh > 10f && refresh < 250f) {
                        displayFps = Math.round(refresh);
                    }
                } catch (Throwable ignored) {
                }
            }
        } catch (Throwable t) {
            log("获取 DisplayInfo 失败: " + t.getMessage());
        }
    }

    /**
     * 无 AIDL 手写 IRotationWatcher Binder Stub，监听屏幕旋转。
     */
    private static void registerRotationWatcher() {
        if (windowManager == null) return;
        try {
            final String descriptor = "android.view.IRotationWatcher";
            Binder stub = new Binder() {
                @Override
                protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws android.os.RemoteException {
                    if (code == INTERFACE_TRANSACTION) {
                        if (reply != null) reply.writeString(descriptor);
                        return true;
                    }
                    if (code == FIRST_CALL_TRANSACTION) {
                        data.enforceInterface(descriptor);
                        int rotation = data.readInt();
                        displayRotation = rotation;
                        refreshDisplayInfo();
                        sendDisplayInfo();
                        return true;
                    }
                    return super.onTransact(code, data, reply, flags);
                }
            };
            Class<?> ifaceClass = Class.forName(descriptor);
            Object watcher = Class.forName(descriptor + "$Stub")
                    .getMethod("asInterface", IBinder.class)
                    .invoke(null, stub);
            try {
                Method m = windowManager.getClass().getMethod("watchRotation", ifaceClass, int.class);
                m.invoke(windowManager, watcher, 0);
            } catch (NoSuchMethodException e) {
                Method m = windowManager.getClass().getMethod("watchRotation", ifaceClass);
                m.invoke(windowManager, watcher);
            }
        } catch (Throwable t) {
            log("注册旋转监听失败: " + t.getMessage());
        }
    }

    /**
     * 无 AIDL 手写 IOnPrimaryClipChangedListener Binder Stub，监听剪贴板变化。
     */
    private static void registerClipboardListener() {
        if (clipboardManager == null) return;
        try {
            final String descriptor = "android.content.IOnPrimaryClipChangedListener";
            Binder stub = new Binder() {
                @Override
                protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws android.os.RemoteException {
                    if (code == INTERFACE_TRANSACTION) {
                        if (reply != null) reply.writeString(descriptor);
                        return true;
                    }
                    if (code == FIRST_CALL_TRANSACTION) {
                        data.enforceInterface(descriptor);
                        String text = getClipboardText();
                        if (text != null && !text.isEmpty() && !text.equals(lastClipText)) {
                            lastClipText = text;
                            sendClipboardText(text);
                        }
                        return true;
                    }
                    return super.onTransact(code, data, reply, flags);
                }
            };
            Class<?> ifaceClass = Class.forName(descriptor);
            Object listener = Class.forName(descriptor + "$Stub")
                    .getMethod("asInterface", IBinder.class)
                    .invoke(null, stub);
            for (Method m : clipboardManager.getClass().getMethods()) {
                if (!m.getName().equals("addPrimaryClipChangedListener")) continue;
                Class<?>[] p = m.getParameterTypes();
                try {
                    if (p.length == 2) {
                        m.invoke(clipboardManager, listener, FakeContext.PACKAGE_NAME);
                        return;
                    } else if (p.length == 3) {
                        m.invoke(clipboardManager, listener, FakeContext.PACKAGE_NAME, 0);
                        return;
                    } else if (p.length == 4) {
                        m.invoke(clipboardManager, listener, FakeContext.PACKAGE_NAME, null, 0);
                        return;
                    }
                } catch (Throwable ignored) {
                }
            }
        } catch (Throwable t) {
            log("注册剪贴板监听失败: " + t.getMessage());
        }
    }

    private static String getClipboardText() {
        if (clipboardManager == null) return null;
        try {
            for (Method m : clipboardManager.getClass().getMethods()) {
                if (!m.getName().equals("getPrimaryClip")) continue;
                Class<?>[] p = m.getParameterTypes();
                ClipData clip = null;
                try {
                    if (p.length == 1) clip = (ClipData) m.invoke(clipboardManager, FakeContext.PACKAGE_NAME);
                    else if (p.length == 2) clip = (ClipData) m.invoke(clipboardManager, FakeContext.PACKAGE_NAME, 0);
                    else if (p.length == 3) clip = (ClipData) m.invoke(clipboardManager, FakeContext.PACKAGE_NAME, null, 0);
                    else if (p.length == 4) clip = (ClipData) m.invoke(clipboardManager, FakeContext.PACKAGE_NAME, null, 0, 0);
                } catch (Throwable ignored) {
                }
                if (clip != null && clip.getItemCount() > 0) {
                    CharSequence cs = clip.getItemAt(0).getText();
                    return cs != null ? cs.toString() : null;
                }
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static boolean setClipboardText(String text) {
        if (clipboardManager == null || text == null) return false;
        lastClipText = text;
        ClipData clip = ClipData.newPlainText("OpenUUYC", text);
        for (Method m : clipboardManager.getClass().getMethods()) {
            if (!m.getName().equals("setPrimaryClip")) continue;
            Class<?>[] p = m.getParameterTypes();
            try {
                if (p.length == 2) {
                    m.invoke(clipboardManager, clip, FakeContext.PACKAGE_NAME);
                    return true;
                } else if (p.length == 3) {
                    m.invoke(clipboardManager, clip, FakeContext.PACKAGE_NAME, 0);
                    return true;
                } else if (p.length == 4) {
                    m.invoke(clipboardManager, clip, FakeContext.PACKAGE_NAME, null, 0);
                    return true;
                } else if (p.length == 5) {
                    m.invoke(clipboardManager, clip, FakeContext.PACKAGE_NAME, null, 0, 0);
                    return true;
                }
            } catch (Throwable ignored) {
            }
        }
        return false;
    }

    private static void readLoop(DataInputStream in) throws IOException {
        while (true) {
            int len = in.readInt();
            int type = in.readUnsignedByte();
            if (len < 0 || len > 8 * 1024 * 1024) {
                throw new IOException("非法帧长度: " + len);
            }
            byte[] payload = new byte[len];
            if (len > 0) in.readFully(payload);
            ByteBuffer bb = ByteBuffer.wrap(payload);

            switch (type) {
                case CMD_START_VIDEO: {
                    if (len >= 17) {
                        int codecType = bb.get() & 0xFF;
                        int w = bb.getInt();
                        int h = bb.getInt();
                        int fps = bb.getInt();
                        int bitrate = bb.getInt();
                        int projOrientation = (len >= 18) ? (bb.get() & 0xFF) : 0;
                        refreshDisplayInfo();
                        if (w <= 0 || h <= 0) {
                            w = displayW;
                            h = displayH;
                        }
                        boolean started = videoEncoder.start(codecType, w, h, fps, bitrate, displayW, displayH, displayLayerStack, projOrientation);
                        if (started) {
                            videoStreamingActive = true;
                            if (keepAwakeEnabled) {
                                backupAndExtendScreenTimeout();
                            }
                        }
                    }
                    break;
                }
                case CMD_STOP_VIDEO:
                    videoStreamingActive = false;
                    restoreScreenTimeout();
                    videoEncoder.stop();
                    break;
                case CMD_SET_BITRATE:
                    if (len >= 4) videoEncoder.setBitrate(bb.getInt());
                    break;
                case CMD_REQUEST_KEYFRAME:
                    videoEncoder.requestKeyframe();
                    break;
                case CMD_START_AUDIO:
                    audioCapturer.start();
                    break;
                case CMD_STOP_AUDIO:
                    audioCapturer.stop();
                    break;
                case CMD_TOUCH_FRAME: {
                    if (len >= 2) {
                        int actionKind = bb.get() & 0xFF;
                        int count = Math.min(10, bb.get() & 0xFF);
                        if (len >= 2 + count * 16) {
                            int[] ids = new int[count];
                            float[] xs = new float[count];
                            float[] ys = new float[count];
                            float[] ps = new float[count];
                            for (int i = 0; i < count; i++) {
                                ids[i] = bb.getInt();
                                xs[i] = bb.getFloat();
                                ys[i] = bb.getFloat();
                                ps[i] = bb.getFloat();
                            }
                            inputInjector.injectTouchFrame(actionKind, ids, xs, ys, ps, displayW, displayH);
                        }
                    }
                    break;
                }
                case CMD_KEY_EVENT:
                    if (len >= 9) {
                        int kc = bb.getInt();
                        int act = bb.get() & 0xFF;
                        int meta = bb.getInt();
                        inputInjector.injectKeyEvent(kc, act, meta);
                    }
                    break;
                case CMD_TEXT_COMMIT:
                    if (len > 0) {
                        inputInjector.injectText(new String(payload, StandardCharsets.UTF_8));
                    }
                    break;
                case CMD_MOUSE_EVENT:
                    if (len >= 21) {
                        int act = bb.get() & 0xFF;
                        float x = bb.getFloat();
                        float y = bb.getFloat();
                        int btn = bb.getInt();
                        float vs = bb.getFloat();
                        float hs = bb.getFloat();
                        inputInjector.injectMouseEvent(act, x, y, btn, vs, hs, displayW, displayH);
                    }
                    break;
                case CMD_SET_CLIPBOARD:
                    if (len > 0) {
                        setClipboardText(new String(payload, StandardCharsets.UTF_8));
                    }
                    break;
                case CMD_SET_SCREEN_POWER:
                    if (len >= 1) {
                        boolean off = (bb.get() & 0xFF) != 0;
                        int mode = off ? SurfaceControlWrapper.POWER_MODE_OFF : SurfaceControlWrapper.POWER_MODE_NORMAL;
                        boolean ok = SurfaceControlWrapper.setAllPhysicalDisplayPowerMode(mode);
                        screenOffByUs = off && ok;
                        sendStatus("{\"screen_off\":" + screenOffByUs + ",\"ok\":" + ok + "}");
                    }
                    break;
                case CMD_WAKE_SCREEN:
                    wakeScreenIfNeeded();
                    break;
                case CMD_SET_KEEP_AWAKE:
                    if (len >= 1) {
                        setKeepAwake((bb.get() & 0xFF) != 0);
                    }
                    break;
                case CMD_PING:
                    sendDisplayInfo();
                    sendStatus("{\"uid\":" + Process.myUid() + ",\"pid\":" + Process.myPid() + ",\"pong\":true}");
                    break;
                default:
                    break;
            }
        }
    }

    private static void wakeScreenIfNeeded() {
        try {
            if (isInteractiveMethod != null && powerManagerService != null) {
                boolean interactive = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE)
                        ? (Boolean) isInteractiveMethod.invoke(powerManagerService, 0)
                        : (Boolean) isInteractiveMethod.invoke(powerManagerService);
                if (!interactive) {
                    inputInjector.injectKeyTap(KeyEvent.KEYCODE_WAKEUP, 0);
                }
            } else {
                pokeUserActivity();
            }
        } catch (Throwable ignored) {
        }
    }

    private static void pokeUserActivity() {
        if (userActivityMethod == null || powerManagerService == null) return;
        try {
            long now = SystemClock.uptimeMillis();
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                userActivityMethod.invoke(powerManagerService, 0, now, 0, 0);
            } else {
                userActivityMethod.invoke(powerManagerService, now, 0, 0);
            }
        } catch (Throwable ignored) {
        }
    }

    private static void backupAndExtendScreenTimeout() {
        try {
            String orig = execQuick("cat " + SCREEN_TIMEOUT_BACKUP).trim();
            if (!orig.matches("\\d+")) {
                orig = execQuick("settings get system screen_off_timeout").trim();
                if (!orig.matches("\\d+")) return;
                execQuick("mkdir -p /data/adb/openuuyc && echo " + orig + " > " + SCREEN_TIMEOUT_BACKUP);
            }
            execQuick("settings put system screen_off_timeout 86400000");
        } catch (Throwable ignored) {
        }
    }

    private static void restoreScreenTimeout() {
        try {
            String orig = execQuick("cat " + SCREEN_TIMEOUT_BACKUP).trim();
            if (!orig.matches("\\d+")) return;
            execQuick("settings put system screen_off_timeout " + orig + " && rm -f " + SCREEN_TIMEOUT_BACKUP);
        } catch (Throwable ignored) {
        }
    }

    private static String execQuick(String cmd) {
        ProcessBuilder pb = new ProcessBuilder("sh", "-c", cmd);
        java.lang.Process p = null;
        try {
            p = pb.start();
            StringBuilder sb = new StringBuilder();
            try (BufferedReader r = new BufferedReader(new InputStreamReader(p.getInputStream()))) {
                String line;
                while ((line = r.readLine()) != null) {
                    sb.append(line).append('\n');
                }
            }
            p.waitFor();
            return sb.toString();
        } catch (Throwable ignored) {
            return "";
        } finally {
            if (p != null) p.destroy();
        }
    }

    private static void sendFrame(int type, byte[] payload) {
        DataOutputStream out = outStream;
        if (out == null) return;
        synchronized (writeLock) {
            try {
                out.writeInt(payload.length);
                out.writeByte(type);
                if (payload.length > 0) out.write(payload);
                out.flush();
            } catch (IOException e) {
                log("发送帧失败: " + e.getMessage());
            }
        }
    }

    private static void sendDisplayInfo() {
        ByteBuffer bb = ByteBuffer.allocate(20);
        bb.putInt(displayW);
        bb.putInt(displayH);
        bb.putInt(displayRotation);
        bb.putInt(displayFps);
        bb.putInt(hwCaps);
        sendFrame(EVT_DISPLAY_INFO, bb.array());
    }

    private static void sendVideoFrame(int codecType, boolean keyframe, int viewerRotCode, int w, int h, long ptsUs, byte[] annexB) {
        ByteBuffer bb = ByteBuffer.allocate(14 + annexB.length);
        bb.put((byte) codecType);
        bb.put((byte) ((keyframe ? 1 : 0) | ((viewerRotCode & 0x03) << 1)));
        bb.putShort((short) w);
        bb.putShort((short) h);
        bb.putLong(ptsUs);
        bb.put(annexB);
        sendFrame(EVT_VIDEO_FRAME, bb.array());
    }

    private static void sendAudioPcm(int sampleRate, int channels, int format, byte[] pcm) {
        ByteBuffer bb = ByteBuffer.allocate(6 + pcm.length);
        bb.putInt(sampleRate);
        bb.put((byte) channels);
        bb.put((byte) format);
        bb.put(pcm);
        sendFrame(EVT_AUDIO_PCM, bb.array());
    }

    private static void sendClipboardText(String text) {
        sendFrame(EVT_CLIPBOARD_TEXT, text.getBytes(StandardCharsets.UTF_8));
    }

    private static void sendStatus(String json) {
        sendFrame(EVT_STATUS, json.getBytes(StandardCharsets.UTF_8));
    }

    private static void cleanup() {
        try {
            if (videoEncoder != null) videoEncoder.stop();
        } catch (Throwable ignored) {
        }
        try {
            if (audioCapturer != null) audioCapturer.stop();
        } catch (Throwable ignored) {
        }
        videoStreamingActive = false;
        restoreScreenTimeout();
        if (screenOffByUs) {
            try {
                SurfaceControlWrapper.setAllPhysicalDisplayPowerMode(SurfaceControlWrapper.POWER_MODE_NORMAL);
            } catch (Throwable ignored) {
            }
            screenOffByUs = false;
        }
        try {
            setKeepAwake(false);
        } catch (Throwable ignored) {
        }
    }

    static void log(String msg) {
        System.err.println("[OpenUUYCAgent] " + msg);
    }
}
