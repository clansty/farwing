package ren.onekb.openuuyc.agent;

import android.annotation.SuppressLint;
import android.graphics.Rect;
import android.os.Build;
import android.os.IBinder;
import android.view.Surface;

import java.lang.reflect.Method;

/**
 * 兼容 Android 10~16 的 SurfaceControl / DisplayControl 反射封装。
 * 借鉴 Easycontrol 与 OpenUU 的适配逻辑，支持创建镜像虚拟屏与控制物理屏背光电源（隐私屏）。
 */
@SuppressLint("PrivateApi")
public final class SurfaceControlWrapper {
    public static final int POWER_MODE_OFF = 0;
    public static final int POWER_MODE_NORMAL = 2;

    private static Class<?> scClass;
    private static Class<?> displayControlClass;
    private static boolean triedLoadDisplayControl;

    private static Method createDisplayMethod;
    private static Method destroyDisplayMethod;
    private static Method setDisplayPowerModeMethod;
    private static Method getPhysicalDisplayIdsMethod;
    private static Method getPhysicalDisplayTokenMethod;
    private static Method getBuiltInDisplayMethod;
    private static Method getInternalDisplayTokenMethod;

    private static boolean useTransaction;
    private static Class<?> transactionClass;
    private static Method txSetDisplaySurface;
    private static Method txSetDisplayProjection;
    private static Method txSetDisplayLayerStack;
    private static Method txApply;
    private static Method txClose;
    private static Object currentTransaction;

    public static void init() throws ClassNotFoundException {
        scClass = Class.forName("android.view.SurfaceControl");
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                try {
                    getPhysicalDisplayIdsMethod = scClass.getMethod("getPhysicalDisplayIds");
                    getPhysicalDisplayTokenMethod = scClass.getMethod("getPhysicalDisplayToken", long.class);
                } catch (Exception ignored) {
                    if (loadDisplayControl()) {
                        getPhysicalDisplayIdsMethod = displayControlClass.getMethod("getPhysicalDisplayIds");
                        getPhysicalDisplayTokenMethod = displayControlClass.getMethod("getPhysicalDisplayToken", long.class);
                    }
                }
                try {
                    getInternalDisplayTokenMethod = scClass.getMethod("getInternalDisplayToken");
                } catch (Exception ignored) {
                }
            }
            setDisplayPowerModeMethod = scClass.getMethod("setDisplayPowerMode", IBinder.class, int.class);
        } catch (Exception ignored) {
        }

        // Android 15 移除了 SurfaceControl.createDisplay/destroyDisplay，迁移到 DisplayControl
        try {
            createDisplayMethod = scClass.getMethod("createDisplay", String.class, boolean.class);
            destroyDisplayMethod = scClass.getMethod("destroyDisplay", IBinder.class);
        } catch (Exception ignored) {
            try {
                if (loadDisplayControl()) {
                    createDisplayMethod = displayControlClass.getMethod("createVirtualDisplay", String.class, boolean.class);
                    destroyDisplayMethod = displayControlClass.getMethod("destroyVirtualDisplay", IBinder.class);
                }
            } catch (Exception ignored2) {
            }
        }

        if (Build.VERSION.SDK_INT >= 35) {
            try {
                transactionClass = Class.forName("android.view.SurfaceControl$Transaction");
                txSetDisplaySurface = transactionClass.getMethod("setDisplaySurface", IBinder.class, Surface.class);
                txSetDisplayProjection = transactionClass.getMethod("setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class);
                txSetDisplayLayerStack = transactionClass.getMethod("setDisplayLayerStack", IBinder.class, int.class);
                txApply = transactionClass.getMethod("apply");
                txClose = transactionClass.getMethod("close");
                useTransaction = true;
            } catch (Exception ignored) {
            }
        }
    }

    private static synchronized boolean loadDisplayControl() {
        if (displayControlClass != null) return true;
        if (triedLoadDisplayControl) return false;
        triedLoadDisplayControl = true;
        try {
            Method createClassLoader = Class.forName("com.android.internal.os.ClassLoaderFactory")
                    .getDeclaredMethod("createClassLoader", String.class, String.class, String.class,
                            ClassLoader.class, int.class, boolean.class, String.class);
            String sysCp = android.system.Os.getenv("SYSTEMSERVERCLASSPATH");
            if (sysCp == null || sysCp.isEmpty()) {
                sysCp = "/system/framework/services.jar";
            }
            ClassLoader cl = (ClassLoader) createClassLoader.invoke(
                    null, sysCp, null, null, ClassLoader.getSystemClassLoader(), 0, true, null);
            displayControlClass = cl.loadClass("com.android.server.display.DisplayControl");
            // 必须显式加载 android_servers，否则 DisplayControl 的 native 方法会 UnsatisfiedLinkError
            Method loadLib = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
            loadLib.setAccessible(true);
            loadLib.invoke(Runtime.getRuntime(), displayControlClass, "android_servers");
            return true;
        } catch (Throwable ignored) {
            try {
                ClassLoader cl = new dalvik.system.PathClassLoader(
                        "/system/framework/services.jar",
                        "/system/lib64:/system/lib",
                        ClassLoader.getSystemClassLoader());
                displayControlClass = cl.loadClass("com.android.server.display.DisplayControl");
                Method loadLib = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
                loadLib.setAccessible(true);
                loadLib.invoke(Runtime.getRuntime(), displayControlClass, "android_servers");
                return true;
            } catch (Throwable ignored2) {
                return false;
            }
        }
    }

    public static IBinder createDisplay(String name, boolean secure) throws Exception {
        if (createDisplayMethod == null) {
            throw new IllegalStateException("createDisplay 不可用");
        }
        return (IBinder) createDisplayMethod.invoke(null, name, secure);
    }

    public static void destroyDisplay(IBinder token) {
        if (token == null || destroyDisplayMethod == null) return;
        try {
            destroyDisplayMethod.invoke(null, token);
        } catch (Exception ignored) {
        }
    }

    public static synchronized void applyProjection(
            IBinder displayToken,
            Surface surface,
            Rect sourceRect,
            Rect destRect,
            int layerStack,
            int orientation
    ) throws Exception {
        int safeOrientation = orientation & 3;
        if (useTransaction && transactionClass != null) {
            Object tx = null;
            try {
                tx = transactionClass.getConstructor().newInstance();
                txSetDisplaySurface.invoke(tx, displayToken, surface);
                txSetDisplayProjection.invoke(tx, displayToken, safeOrientation, sourceRect, destRect);
                txSetDisplayLayerStack.invoke(tx, displayToken, layerStack);
                txApply.invoke(tx);
                return;
            } finally {
                if (tx != null && txClose != null) {
                    try {
                        txClose.invoke(tx);
                    } catch (Exception ignored) {
                    }
                }
            }
        }
        scClass.getMethod("openTransaction").invoke(null);
        try {
            scClass.getMethod("setDisplaySurface", IBinder.class, Surface.class)
                    .invoke(null, displayToken, surface);
            scClass.getMethod("setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class)
                    .invoke(null, displayToken, safeOrientation, sourceRect, destRect);
            scClass.getMethod("setDisplayLayerStack", IBinder.class, int.class)
                    .invoke(null, displayToken, layerStack);
        } finally {
            scClass.getMethod("closeTransaction").invoke(null);
        }
    }

    public static boolean setAllPhysicalDisplayPowerMode(int mode) {
        if (setDisplayPowerModeMethod == null) return false;
        boolean anyOk = false;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            if (getPhysicalDisplayIdsMethod != null && getPhysicalDisplayTokenMethod != null) {
                try {
                    long[] ids = (long[]) getPhysicalDisplayIdsMethod.invoke(null);
                    if (ids != null) {
                        for (long id : ids) {
                            IBinder token = (IBinder) getPhysicalDisplayTokenMethod.invoke(null, id);
                            if (token != null) {
                                setDisplayPowerModeMethod.invoke(null, token, mode);
                                anyOk = true;
                            }
                        }
                    }
                } catch (Throwable ignored) {
                }
            }
            if (!anyOk && getInternalDisplayTokenMethod != null) {
                try {
                    IBinder token = (IBinder) getInternalDisplayTokenMethod.invoke(null);
                    if (token != null) {
                        setDisplayPowerModeMethod.invoke(null, token, mode);
                        anyOk = true;
                    }
                } catch (Throwable ignored) {
                }
            }
        }
        if (!anyOk) {
            try {
                if (getBuiltInDisplayMethod == null) {
                    getBuiltInDisplayMethod = scClass.getMethod("getBuiltInDisplay", int.class);
                }
                IBinder token = (IBinder) getBuiltInDisplayMethod.invoke(null, 0);
                if (token != null) {
                    setDisplayPowerModeMethod.invoke(null, token, mode);
                    anyOk = true;
                }
            } catch (Throwable ignored) {
            }
        }
        return anyOk;
    }
}
