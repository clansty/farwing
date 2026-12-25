package ren.onekb.openuuyc.agent;

import android.graphics.Rect;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import android.os.Build;
import android.os.Bundle;
import android.os.IBinder;
import android.view.Surface;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * 低延迟 Surface 硬件视频编码器（H.264 / HEVC Annex-B）。
 * 关键设计：
 * - 不启用 KEY_INTRA_REFRESH_PERIOD，避免部分芯片忽略 RTCP PLI 关键帧请求；
 * - 强制每个 IDR 关键帧自带完整 Annex-B VPS/SPS/PPS，并缓存最近完整 IDR 供秒出重放；
 * - 运行期支持热更新码率，分辨率/旋转/codec 变化时重建编码器。
 */
public final class VideoEncoder {
    public static final int CODEC_H264 = 1;
    public static final int CODEC_HEVC = 2;
    private static final byte[] ANNEX_B_START = new byte[]{0, 0, 0, 1};

    public interface PacketListener {
        void onPacket(int codec, boolean keyframe, int viewerRotCode, int width, int height, long ptsUs, byte[] annexB);
    }

    private final PacketListener listener;
    private final Object lifecycleLock = new Object();
    private final Object csdLock = new Object();

    private volatile boolean running;
    private volatile int activeCodec = CODEC_H264;
    private volatile int activeWidth;
    private volatile int activeHeight;
    private volatile int activeFps = 60;
    private volatile int activeBitrate = 4_000_000;
    private volatile int activeProjOrientation;
    private volatile int activeViewerRotCode;
    private final AtomicBoolean pendingSync = new AtomicBoolean(false);
    private volatile long lastEmitNano;

    private IBinder displayToken;
    private MediaCodec codec;
    private Surface inputSurface;
    private Thread drainThread;

    private byte[] cachedCsd;
    private byte[] latestCompleteIdr;

    public VideoEncoder(PacketListener listener) {
        this.listener = listener;
    }

    public static int detectHardwareCaps() {
        int mask = 0;
        try {
            MediaCodecList list = new MediaCodecList(MediaCodecList.REGULAR_CODECS);
            for (MediaCodecInfo info : list.getCodecInfos()) {
                if (!info.isEncoder()) continue;
                String lower = info.getName().toLowerCase();
                boolean sw = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
                        ? info.isSoftwareOnly()
                        : (lower.startsWith("omx.google.") || lower.startsWith("c2.android."));
                if (sw) continue;
                for (String type : info.getSupportedTypes()) {
                    if (MediaFormat.MIMETYPE_VIDEO_AVC.equalsIgnoreCase(type)) {
                        mask |= 1;
                    } else if (MediaFormat.MIMETYPE_VIDEO_HEVC.equalsIgnoreCase(type)) {
                        mask |= 2;
                    }
                }
            }
        } catch (Throwable ignored) {
        }
        return mask == 0 ? 1 : mask;
    }

    public boolean start(
            int requestedCodec,
            int outWidth,
            int outHeight,
            int fps,
            int bitrateBps,
            int srcWidth,
            int srcHeight,
            int layerStack,
            int projOrientation
    ) {
        synchronized (lifecycleLock) {
            stopLocked();
            int safeProj = projOrientation & 3;
            int viewerRot = (4 - safeProj) & 3;
            // 优先按 2 对齐保留精确 1920x1080，避免无谓补边成 1088；仅在编码器要求或不支持时退回 align16。
            int baseW = alignTo(Math.max(256, outWidth), 2);
            int baseH = alignTo(Math.max(256, outHeight), 2);
            int safeFps = Math.max(15, Math.min(120, fps));
            int safeBitrate = Math.max(200_000, Math.min(30_000_000, bitrateBps));

            try {
                boolean secure = Build.VERSION.SDK_INT < Build.VERSION_CODES.R
                        || (Build.VERSION.SDK_INT == Build.VERSION_CODES.R && !"S".equals(Build.VERSION.CODENAME));
                displayToken = SurfaceControlWrapper.createDisplay("openuuyc", secure);
            } catch (Exception e) {
                AgentMain.log("创建 shadow display 失败: " + e.getMessage());
                return false;
            }

            List<String> mimeOrder = new ArrayList<>();
            if (requestedCodec == CODEC_HEVC) {
                mimeOrder.add(MediaFormat.MIMETYPE_VIDEO_HEVC);
                mimeOrder.add(MediaFormat.MIMETYPE_VIDEO_AVC);
            } else {
                mimeOrder.add(MediaFormat.MIMETYPE_VIDEO_AVC);
            }

            MediaCodec created = null;
            Surface surf = null;
            int selectedCodec = CODEC_H264;
            int selectedW = baseW;
            int selectedH = baseH;
            for (String mime : mimeOrder) {
                boolean isHevc = MediaFormat.MIMETYPE_VIDEO_HEVC.equals(mime);
                List<String> candidates = findEncoderCandidates(mime, baseW, baseH, isHevc);
                for (String name : candidates) {
                    int candW = baseW;
                    int candH = baseH;
                    try {
                        MediaCodecInfo.CodecCapabilities caps = findCodecCapabilities(name, mime);
                        if (caps != null && caps.getVideoCapabilities() != null) {
                            MediaCodecInfo.VideoCapabilities vc = caps.getVideoCapabilities();
                            int wAlign = Math.max(2, vc.getWidthAlignment());
                            int hAlign = Math.max(2, vc.getHeightAlignment());
                            candW = alignTo(baseW, wAlign);
                            candH = alignTo(baseH, hAlign);
                            if (!vc.isSizeSupported(candW, candH)) {
                                candW = alignTo(baseW, 16);
                                candH = alignTo(baseH, 16);
                            }
                        }
                    } catch (Throwable ignored) {
                    }
                    // 3 档低延迟降级：2=全开含 KEY_LOW_LATENCY；1=OMX 实时档（不含 KEY_LOW_LATENCY）；0=最小兼容档。
                    // 避免老旧 OMX 编码器仅因不认 KEY_LOW_LATENCY 而连带丢掉 MAX_B_FRAMES=0 与 PRIORITY=0。
                    for (int tier : new int[]{2, 1, 0}) {
                        MediaCodec mc = null;
                        Surface s = null;
                        try {
                            mc = (name != null)
                                    ? MediaCodec.createByCodecName(name)
                                    : MediaCodec.createEncoderByType(mime);
                            MediaFormat fmt = MediaFormat.createVideoFormat(mime, candW, candH);
                            fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
                            fmt.setInteger(MediaFormat.KEY_BIT_RATE, safeBitrate);
                            fmt.setInteger(MediaFormat.KEY_FRAME_RATE, safeFps);
                            // 关键帧按需由 RTCP PLI 触发，避免每 3 秒定时 IDR 冲击拥塞控制。
                            fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 300);
                            fmt.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 500_000L);
                            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                                fmt.setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, safeFps);
                            } else {
                                fmt.setFloat("max-fps-to-encoder", safeFps);
                            }
                            if (tier >= 1) {
                                fmt.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0);
                                fmt.setInteger(MediaFormat.KEY_PRIORITY, 0);
                                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                                    fmt.setInteger(MediaFormat.KEY_OPERATING_RATE, safeFps);
                                }
                                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                                    fmt.setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1);
                                }
                            }
                            if (tier >= 2 && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                                fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1);
                            }
                            mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                            s = mc.createInputSurface();
                            // SurfaceControl.setDisplayProjection 的 destRect 在旋转 90°/270° 时处于旋转后的坐标系，
                            // 需交换宽高传入 (candH, candW)，否则画面会横向拉伸裁切并只占半屏。
                            boolean swapDest = (safeProj == 1 || safeProj == 3);
                            Rect destRect = swapDest
                                    ? new Rect(0, 0, candH, candW)
                                    : new Rect(0, 0, candW, candH);
                            SurfaceControlWrapper.applyProjection(
                                    displayToken,
                                    s,
                                    new Rect(0, 0, srcWidth, srcHeight),
                                    destRect,
                                    layerStack,
                                    safeProj
                            );
                            mc.start();
                            created = mc;
                            surf = s;
                            selectedCodec = isHevc ? CODEC_HEVC : CODEC_H264;
                            selectedW = candW;
                            selectedH = candH;
                            AgentMain.log("编码器已启动: " + mc.getName() + " " + candW + "x" + candH
                                    + "@" + safeFps + "fps " + (safeBitrate / 1000) + "kbps tier=" + tier
                                    + " rot=" + (safeProj * 90));
                            break;
                        } catch (Throwable t) {
                            if (s != null) {
                                try {
                                    s.release();
                                } catch (Exception ignored) {
                                }
                            }
                            if (mc != null) {
                                try {
                                    mc.release();
                                } catch (Exception ignored) {
                                }
                            }
                        }
                    }
                    if (created != null) break;
                }
                if (created != null) break;
            }

            if (created == null || surf == null) {
                SurfaceControlWrapper.destroyDisplay(displayToken);
                displayToken = null;
                return false;
            }

            synchronized (csdLock) {
                cachedCsd = null;
                latestCompleteIdr = null;
            }
            lastEmitNano = 0L;
            codec = created;
            inputSurface = surf;
            activeCodec = selectedCodec;
            activeWidth = selectedW;
            activeHeight = selectedH;
            activeFps = safeFps;
            activeBitrate = safeBitrate;
            activeProjOrientation = safeProj;
            activeViewerRotCode = viewerRot;
            running = true;

            drainThread = new Thread(this::drainLoop, "OpenUUYCVidDrain");
            drainThread.setPriority(Thread.MAX_PRIORITY);
            drainThread.setDaemon(true);
            drainThread.start();
            return true;
        }
    }

    public void setBitrate(int bitrateBps) {
        int clamped = Math.max(200_000, Math.min(30_000_000, bitrateBps));
        if (clamped == activeBitrate) return;
        activeBitrate = clamped;
        MediaCodec mc = codec;
        if (mc != null && running) {
            try {
                Bundle params = new Bundle();
                params.putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, clamped);
                mc.setParameters(params);
            } catch (Exception ignored) {
            }
        }
    }

    public void requestKeyframe() {
        pendingSync.set(true);
        MediaCodec mc = codec;
        if (mc != null && running) {
            try {
                Bundle params = new Bundle();
                params.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                mc.setParameters(params);
            } catch (Exception ignored) {
            }
        }
        // 仅在静止屏（距上次出帧超过 150ms）时重放缓存 IDR；动态画面直接让编码器吐新同步帧，
        // 避免一次 PLI 连发两帧大 IDR 撑爆拥塞控制。
        long nowNano = System.nanoTime();
        long prevNano = lastEmitNano;
        if (prevNano == 0L || (nowNano - prevNano) > 150_000_000L) {
            byte[] replay;
            synchronized (csdLock) {
                replay = latestCompleteIdr;
            }
            if (replay != null && running) {
                lastEmitNano = nowNano;
                listener.onPacket(activeCodec, true, activeViewerRotCode, activeWidth, activeHeight, nowNano / 1_000L, replay);
            }
        }
    }

    public void stop() {
        synchronized (lifecycleLock) {
            stopLocked();
        }
    }

    private void stopLocked() {
        running = false;
        Thread dt = drainThread;
        drainThread = null;
        if (dt != null && dt != Thread.currentThread()) {
            dt.interrupt();
            try {
                dt.join(500);
            } catch (InterruptedException ignored) {
            }
        }
        if (codec != null) {
            try {
                codec.stop();
            } catch (Exception ignored) {
            }
            try {
                codec.release();
            } catch (Exception ignored) {
            }
            codec = null;
        }
        if (inputSurface != null) {
            try {
                inputSurface.release();
            } catch (Exception ignored) {
            }
            inputSurface = null;
        }
        if (displayToken != null) {
            SurfaceControlWrapper.destroyDisplay(displayToken);
            displayToken = null;
        }
    }

    private void drainLoop() {
        MediaCodec mc = codec;
        if (mc == null) return;
        MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
        while (running && !Thread.currentThread().isInterrupted()) {
            if (pendingSync.compareAndSet(true, false)) {
                try {
                    Bundle b = new Bundle();
                    b.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                    mc.setParameters(b);
                } catch (Exception ignored) {
                }
            }
            int outIdx;
            try {
                outIdx = mc.dequeueOutputBuffer(info, 20_000L);
            } catch (Throwable t) {
                if (running) {
                    AgentMain.log("编码器 dequeue 异常: " + t.getMessage());
                }
                break;
            }
            if (outIdx == MediaCodec.INFO_TRY_AGAIN_LATER) {
                continue;
            }
            if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                try {
                    extractCsd(mc.getOutputFormat());
                } catch (Exception ignored) {
                }
                continue;
            }
            if (outIdx >= 0) {
                try {
                    ByteBuffer buf = mc.getOutputBuffer(outIdx);
                    if (buf != null && info.size > 0) {
                        buf.position(info.offset);
                        buf.limit(info.offset + info.size);
                        byte[] raw = new byte[info.size];
                        buf.get(raw);
                        handleBuffer(raw, info);
                    }
                } finally {
                    try {
                        mc.releaseOutputBuffer(outIdx, false);
                    } catch (Exception ignored) {
                    }
                }
            }
        }
    }

    private void extractCsd(MediaFormat fmt) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        ByteBuffer csd0 = fmt.getByteBuffer("csd-0");
        if (csd0 != null) {
            ByteBuffer dup = csd0.duplicate();
            byte[] b = new byte[dup.remaining()];
            dup.get(b);
            writeAnnexB(out, b);
        }
        ByteBuffer csd1 = fmt.getByteBuffer("csd-1");
        if (csd1 != null) {
            ByteBuffer dup = csd1.duplicate();
            byte[] b = new byte[dup.remaining()];
            dup.get(b);
            writeAnnexB(out, b);
        }
        byte[] merged = out.toByteArray();
        if (merged.length > 0) {
            synchronized (csdLock) {
                cachedCsd = merged;
            }
        }
    }

    private void handleBuffer(byte[] raw, MediaCodec.BufferInfo info) {
        if ((info.flags & MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) return;
        byte[] annexB = ensureAnnexB(raw);
        if ((info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
            synchronized (csdLock) {
                cachedCsd = annexB;
            }
            return;
        }
        int c = activeCodec;
        boolean isKey = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                || (c == CODEC_HEVC ? containsHevcIdr(annexB) : containsH264Idr(annexB));
        boolean hasCsd = (c == CODEC_HEVC) ? containsHevcParamSets(annexB) : containsH264SpsPps(annexB);
        byte[] packet = annexB;
        if (isKey && !hasCsd) {
            byte[] csd;
            synchronized (csdLock) {
                csd = cachedCsd;
            }
            if (csd != null && csd.length > 0) {
                packet = new byte[csd.length + annexB.length];
                System.arraycopy(csd, 0, packet, 0, csd.length);
                System.arraycopy(annexB, 0, packet, csd.length, annexB.length);
            }
        }
        if (isKey) {
            synchronized (csdLock) {
                latestCompleteIdr = packet;
            }
        }
        long ptsUs = info.presentationTimeUs > 0 ? info.presentationTimeUs : (System.nanoTime() / 1_000L);
        lastEmitNano = System.nanoTime();
        listener.onPacket(c, isKey, activeViewerRotCode, activeWidth, activeHeight, ptsUs, packet);
    }

    private static int alignTo(int v, int align) {
        int a = Math.max(2, align);
        return ((v + (a / 2)) / a) * a;
    }

    private static MediaCodecInfo.CodecCapabilities findCodecCapabilities(String name, String mime) {
        if (name == null) return null;
        try {
            for (MediaCodecInfo info : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
                if (info.isEncoder() && name.equals(info.getName())) {
                    return info.getCapabilitiesForType(mime);
                }
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static void writeAnnexB(ByteArrayOutputStream out, byte[] data) {
        if (data.length == 0) return;
        byte[] norm = ensureAnnexB(data);
        out.write(norm, 0, norm.length);
    }

    private static byte[] ensureAnnexB(byte[] bytes) {
        if (bytes.length >= 4 && bytes[0] == 0 && bytes[1] == 0
                && ((bytes[2] == 0 && bytes[3] == 1) || bytes[2] == 1)) {
            return bytes;
        }
        byte[] out = new byte[bytes.length + 4];
        System.arraycopy(ANNEX_B_START, 0, out, 0, 4);
        System.arraycopy(bytes, 0, out, 4, bytes.length);
        return out;
    }

    private static List<String> findEncoderCandidates(String mime, int w, int h, boolean hardwareOnly) {
        List<String> result = new ArrayList<>();
        if (!hardwareOnly) {
            result.add(null);
        }
        try {
            MediaCodecInfo[] infos = new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos();
            for (MediaCodecInfo info : infos) {
                if (!info.isEncoder()) continue;
                boolean matches = false;
                for (String t : info.getSupportedTypes()) {
                    if (mime.equalsIgnoreCase(t)) {
                        matches = true;
                        break;
                    }
                }
                if (!matches) continue;
                String lower = info.getName().toLowerCase();
                boolean isSw = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
                        ? info.isSoftwareOnly()
                        : (lower.startsWith("c2.android.") || lower.startsWith("omx.google."));
                if (hardwareOnly && isSw) continue;
                MediaCodecInfo.CodecCapabilities caps = info.getCapabilitiesForType(mime);
                boolean hasSurface = false;
                for (int cf : caps.colorFormats) {
                    if (cf == MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface) {
                        hasSurface = true;
                        break;
                    }
                }
                boolean sizeOk = caps.getVideoCapabilities() == null
                        || caps.getVideoCapabilities().isSizeSupported(w, h);
                if (hasSurface && sizeOk && !result.contains(info.getName())) {
                    result.add(info.getName());
                }
            }
        } catch (Throwable ignored) {
        }
        return result;
    }

    private static boolean containsH264SpsPps(byte[] data) {
        boolean sps = false, pps = false;
        int i = 0, n = data.length;
        while (i + 4 <= n) {
            int offset = startCodeLen(data, i);
            if (offset > 0 && i + offset < n) {
                int nal = data[i + offset] & 0x1F;
                if (nal == 7) sps = true;
                else if (nal == 8) pps = true;
                i += offset;
            } else {
                i++;
            }
        }
        return sps && pps;
    }

    private static boolean containsH264Idr(byte[] data) {
        int i = 0, n = data.length;
        while (i + 4 <= n) {
            int offset = startCodeLen(data, i);
            if (offset > 0 && i + offset < n) {
                if ((data[i + offset] & 0x1F) == 5) return true;
                i += offset;
            } else {
                i++;
            }
        }
        return false;
    }

    private static boolean containsHevcParamSets(byte[] data) {
        boolean vps = false, sps = false, pps = false;
        int i = 0, n = data.length;
        while (i + 4 <= n) {
            int offset = startCodeLen(data, i);
            if (offset > 0 && i + offset < n) {
                int nal = (data[i + offset] >> 1) & 0x3F;
                if (nal == 32) vps = true;
                else if (nal == 33) sps = true;
                else if (nal == 34) pps = true;
                i += offset;
            } else {
                i++;
            }
        }
        return vps && sps && pps;
    }

    private static boolean containsHevcIdr(byte[] data) {
        int i = 0, n = data.length;
        while (i + 4 <= n) {
            int offset = startCodeLen(data, i);
            if (offset > 0 && i + offset < n) {
                int nal = (data[i + offset] >> 1) & 0x3F;
                if (nal >= 16 && nal <= 21) return true;
                i += offset;
            } else {
                i++;
            }
        }
        return false;
    }

    private static int startCodeLen(byte[] d, int i) {
        if (d[i] == 0 && d[i + 1] == 0) {
            if (i + 3 < d.length && d[i + 2] == 0 && d[i + 3] == 1) return 4;
            if (d[i + 2] == 1) return 3;
        }
        return 0;
    }
}
