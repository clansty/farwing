package ren.onekb.openuuyc.agent;

import android.annotation.SuppressLint;
import android.os.Build;
import android.os.SystemClock;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;

import java.lang.reflect.Method;
import java.util.HashMap;
import java.util.Map;

/**
 * 原生 InputManager 输入注入：支持最多 10 指多点触控、鼠标/滚轮、键盘按键与文本输入。
 */
@SuppressLint("PrivateApi")
public final class InputInjector {
    private static final int MAX_POINTERS = 10;
    private static final int INJECT_ASYNC = 0;

    private final Object inputManager;
    private final Method injectMethod;
    private final Method setDisplayIdMethod;
    private final KeyCharacterMap keyCharMap;
    private final Runnable onClipboardPasteFallback;
    private final ClipboardSetter clipboardSetter;

    public interface ClipboardSetter {
        boolean setText(String text);
    }

    private final Map<Integer, PointerSlot> activePointers = new HashMap<>();
    private final MotionEvent.PointerProperties[] props = new MotionEvent.PointerProperties[MAX_POINTERS];
    private final MotionEvent.PointerCoords[] coords = new MotionEvent.PointerCoords[MAX_POINTERS];
    private long touchDownTimeMs;
    private long mouseDownTimeMs;

    private static final class PointerSlot {
        final int localId;
        float x;
        float y;
        float pressure;

        PointerSlot(int localId, float x, float y, float pressure) {
            this.localId = localId;
            this.x = x;
            this.y = y;
            this.pressure = pressure;
        }
    }

    public InputInjector(ClipboardSetter clipboardSetter) throws Exception {
        this.clipboardSetter = clipboardSetter;
        this.onClipboardPasteFallback = () -> injectKeyTap(KeyEvent.KEYCODE_PASTE, 0);

        Object target = null;
        try {
            Class<?> global = Class.forName("android.hardware.input.InputManagerGlobal");
            target = global.getDeclaredMethod("getInstance").invoke(null);
        } catch (ClassNotFoundException ignored) {
            target = android.hardware.input.InputManager.class.getDeclaredMethod("getInstance").invoke(null);
        }
        this.inputManager = target;
        this.injectMethod = target.getClass().getMethod("injectInputEvent", InputEvent.class, int.class);
        Method setDisp = null;
        try {
            setDisp = InputEvent.class.getMethod("setDisplayId", int.class);
        } catch (Exception ignored) {
        }
        this.setDisplayIdMethod = setDisp;
        this.keyCharMap = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);

        for (int i = 0; i < MAX_POINTERS; i++) {
            props[i] = new MotionEvent.PointerProperties();
            props[i].toolType = MotionEvent.TOOL_TYPE_FINGER;
            coords[i] = new MotionEvent.PointerCoords();
        }
    }

    public synchronized void injectTouchFrame(
            int actionKind,
            int[] ids,
            float[] normXs,
            float[] normYs,
            float[] pressures,
            int displayW,
            int displayH
    ) {
        int count = Math.min(ids.length, MAX_POINTERS);
        if (count == 0) {
            activePointers.clear();
            return;
        }
        long now = SystemClock.uptimeMillis();
        if (actionKind == 4) {
            // cancel: 清理所有触点并下发 ACTION_CANCEL
            if (!activePointers.isEmpty()) {
                int n = fillArrays();
                if (n > 0) {
                    MotionEvent ev = MotionEvent.obtain(
                            touchDownTimeMs, now, MotionEvent.ACTION_CANCEL,
                            n, props, coords, 0, 0, 1f, 1f, 0, 0,
                            InputDevice.SOURCE_TOUCHSCREEN, 0
                    );
                    injectEvent(ev, 0);
                    ev.recycle();
                }
            }
            activePointers.clear();
            return;
        }

        if (actionKind == 1) {
            // down
            if (activePointers.isEmpty()) {
                touchDownTimeMs = now;
            }
            for (int i = 0; i < count; i++) {
                int id = ids[i];
                float px = clamp(normXs[i], 0f, 1f) * displayW;
                float py = clamp(normYs[i], 0f, 1f) * displayH;
                float pr = pressures[i] > 0f ? Math.min(1f, pressures[i]) : 1f;
                PointerSlot slot = activePointers.get(id);
                if (slot == null) {
                    int localId = allocateLocalId();
                    if (localId < 0) continue;
                    activePointers.put(id, new PointerSlot(localId, px, py, pr));
                    int n = fillArrays();
                    int idx = indexOfLocalId(localId, n);
                    int action = (n == 1)
                            ? MotionEvent.ACTION_DOWN
                            : (MotionEvent.ACTION_POINTER_DOWN | (idx << MotionEvent.ACTION_POINTER_INDEX_SHIFT));
                    dispatchTouch(touchDownTimeMs, now, action, n);
                } else {
                    slot.x = px;
                    slot.y = py;
                    slot.pressure = pr;
                }
            }
        } else if (actionKind == 2) {
            // move
            if (activePointers.isEmpty()) return;
            for (int i = 0; i < count; i++) {
                PointerSlot slot = activePointers.get(ids[i]);
                if (slot != null) {
                    slot.x = clamp(normXs[i], 0f, 1f) * displayW;
                    slot.y = clamp(normYs[i], 0f, 1f) * displayH;
                    slot.pressure = pressures[i] > 0f ? Math.min(1f, pressures[i]) : 1f;
                }
            }
            int n = fillArrays();
            if (n > 0) {
                dispatchTouch(touchDownTimeMs, now, MotionEvent.ACTION_MOVE, n);
            }
        } else if (actionKind == 3) {
            // up: 如果只有一个触点就全部抬起，多指时按 id 抬起对应手指
            for (int i = 0; i < count; i++) {
                int id = ids[i];
                PointerSlot slot = activePointers.get(id);
                if (slot == null) continue;
                slot.x = clamp(normXs[i], 0f, 1f) * displayW;
                slot.y = clamp(normYs[i], 0f, 1f) * displayH;
                int n = fillArrays();
                int idx = indexOfLocalId(slot.localId, n);
                int action = (n <= 1)
                        ? MotionEvent.ACTION_UP
                        : (MotionEvent.ACTION_POINTER_UP | (idx << MotionEvent.ACTION_POINTER_INDEX_SHIFT));
                dispatchTouch(touchDownTimeMs, now, action, n);
                activePointers.remove(id);
            }
        }
    }

    private void dispatchTouch(long downTime, long eventTime, int action, int count) {
        MotionEvent ev = MotionEvent.obtain(
                downTime, eventTime, action, count, props, coords,
                0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0
        );
        injectEvent(ev, 0);
        ev.recycle();
    }

    private int allocateLocalId() {
        for (int candidate = 0; candidate < MAX_POINTERS; candidate++) {
            boolean used = false;
            for (PointerSlot s : activePointers.values()) {
                if (s.localId == candidate) {
                    used = true;
                    break;
                }
            }
            if (!used) return candidate;
        }
        return -1;
    }

    private int fillArrays() {
        int i = 0;
        for (PointerSlot s : activePointers.values()) {
            if (i >= MAX_POINTERS) break;
            props[i].id = s.localId;
            props[i].toolType = MotionEvent.TOOL_TYPE_FINGER;
            coords[i].clear();
            coords[i].x = s.x;
            coords[i].y = s.y;
            coords[i].pressure = s.pressure;
            coords[i].size = 1f;
            i++;
        }
        return i;
    }

    private int indexOfLocalId(int localId, int count) {
        for (int i = 0; i < count; i++) {
            if (props[i].id == localId) return i;
        }
        return 0;
    }

    public synchronized void injectMouseEvent(
            int action,
            float normX,
            float normY,
            int buttonState,
            float vscroll,
            float hscroll,
            int displayW,
            int displayH
    ) {
        long now = SystemClock.uptimeMillis();
        if (action == MotionEvent.ACTION_DOWN) {
            mouseDownTimeMs = now;
        }
        float sx = clamp(normX, 0f, 1f) * displayW;
        float sy = clamp(normY, 0f, 1f) * displayH;
        MotionEvent.PointerProperties[] p = new MotionEvent.PointerProperties[]{new MotionEvent.PointerProperties()};
        p[0].id = 0;
        p[0].toolType = MotionEvent.TOOL_TYPE_MOUSE;
        MotionEvent.PointerCoords[] c = new MotionEvent.PointerCoords[]{new MotionEvent.PointerCoords()};
        c[0].x = sx;
        c[0].y = sy;
        if (action == MotionEvent.ACTION_SCROLL) {
            c[0].setAxisValue(MotionEvent.AXIS_VSCROLL, vscroll);
            c[0].setAxisValue(MotionEvent.AXIS_HSCROLL, hscroll);
        }
        int effectiveBtn = (action == MotionEvent.ACTION_DOWN || action == MotionEvent.ACTION_MOVE) ? buttonState : 0;
        long downTime = (action == MotionEvent.ACTION_UP) ? mouseDownTimeMs : now;
        MotionEvent ev = MotionEvent.obtain(
                downTime, now, action, 1, p, c, 0, effectiveBtn,
                1f, 1f, 0, 0, InputDevice.SOURCE_MOUSE, 0
        );
        injectEvent(ev, 0);
        ev.recycle();
    }

    public void injectKeyEvent(int keyCode, int action, int metaState) {
        long now = SystemClock.uptimeMillis();
        KeyEvent ev = new KeyEvent(
                now, now, action, keyCode, 0, metaState,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD
        );
        injectEvent(ev, 0);
    }

    public void injectKeyTap(int keyCode, int metaState) {
        injectKeyEvent(keyCode, KeyEvent.ACTION_DOWN, metaState);
        injectKeyEvent(keyCode, KeyEvent.ACTION_UP, metaState);
    }

    public void injectText(String text) {
        if (text == null || text.isEmpty()) return;
        StringBuilder ascii = new StringBuilder();
        StringBuilder nonAscii = new StringBuilder();
        for (int i = 0; i < text.length(); i++) {
            char ch = text.charAt(i);
            if (ch == '\r' || ch == '\n' || ch == '\t' || (ch >= 0x20 && ch <= 0x7E)) {
                if (nonAscii.length() > 0) {
                    pasteText(nonAscii.toString());
                    nonAscii.setLength(0);
                }
                ascii.append(ch);
            } else {
                if (ascii.length() > 0) {
                    typeAscii(ascii.toString());
                    ascii.setLength(0);
                }
                nonAscii.append(ch);
            }
        }
        if (ascii.length() > 0) typeAscii(ascii.toString());
        if (nonAscii.length() > 0) pasteText(nonAscii.toString());
    }

    private void typeAscii(String s) {
        for (int i = 0; i < s.length(); i++) {
            char ch = s.charAt(i);
            if (ch == '\r') continue;
            if (ch == '\n') {
                injectKeyTap(KeyEvent.KEYCODE_ENTER, 0);
            } else if (ch == '\t') {
                injectKeyTap(KeyEvent.KEYCODE_TAB, 0);
            } else {
                KeyEvent[] events = keyCharMap.getEvents(new char[]{ch});
                if (events != null) {
                    long now = SystemClock.uptimeMillis();
                    for (KeyEvent raw : events) {
                        KeyEvent ev = new KeyEvent(
                                now, now, raw.getAction(), raw.getKeyCode(),
                                raw.getRepeatCount(), raw.getMetaState(),
                                KeyCharacterMap.VIRTUAL_KEYBOARD, raw.getScanCode(),
                                raw.getFlags(), InputDevice.SOURCE_KEYBOARD
                        );
                        injectEvent(ev, 0);
                    }
                } else {
                    pasteText(String.valueOf(ch));
                }
            }
        }
    }

    private void pasteText(String s) {
        if (clipboardSetter != null && clipboardSetter.setText(s)) {
            onClipboardPasteFallback.run();
        }
    }

    private void injectEvent(InputEvent event, int displayId) {
        try {
            if (displayId != 0 && setDisplayIdMethod != null) {
                setDisplayIdMethod.invoke(event, displayId);
            }
            injectMethod.invoke(inputManager, event, INJECT_ASYNC);
        } catch (Throwable ignored) {
        }
    }

    private static float clamp(float v, float lo, float hi) {
        return Math.max(lo, Math.min(hi, v));
    }
}
