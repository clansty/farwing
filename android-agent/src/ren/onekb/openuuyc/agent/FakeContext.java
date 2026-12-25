package ren.onekb.openuuyc.agent;

import android.annotation.TargetApi;
import android.content.AttributionSource;
import android.content.Context;
import android.content.MutableContextWrapper;
import android.os.Build;
import android.os.Process;

/**
 * 伪装成 com.android.shell 的 Context，用于 UID 2000 下调用 DisplayManager / AudioRecord / Clipboard。
 */
public final class FakeContext extends MutableContextWrapper {
    public static final String PACKAGE_NAME = "com.android.shell";
    private static final FakeContext INSTANCE = new FakeContext();

    public static FakeContext get() {
        return INSTANCE;
    }

    private FakeContext() {
        super(null);
    }

    public void attachSystemContext(Context base) {
        if (base != null && getBaseContext() == null) {
            attachBaseContext(base);
        }
    }

    @Override
    public String getPackageName() {
        return PACKAGE_NAME;
    }

    @Override
    public String getOpPackageName() {
        return PACKAGE_NAME;
    }

    @TargetApi(Build.VERSION_CODES.S)
    @Override
    public AttributionSource getAttributionSource() {
        int uid = Process.myUid();
        if (uid == 0) {
            uid = Process.SHELL_UID;
        }
        AttributionSource.Builder builder = new AttributionSource.Builder(uid);
        builder.setPackageName(PACKAGE_NAME);
        return builder.build();
    }

    @Override
    public int getDeviceId() {
        return 0;
    }
}
