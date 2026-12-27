package com.qemuplay.ime;

import android.graphics.Color;
import android.graphics.drawable.ColorDrawable;
import android.inputmethodservice.InputMethodService;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.text.InputType;
import android.util.Base64;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Headless host-keyboard IME for QemuPlay.
 *
 * Suppresses the soft keyboard bar completely and bridges Unicode text input
 * plus exact editable-field focus state over loopback TCP to qp_apk_label.
 */
public final class HostKeyboardService extends InputMethodService {
    private static final String BRIDGE_HOST = "127.0.0.1";
    private static final int BRIDGE_PORT = 28941;

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final Object socketLock = new Object();
    private final ExecutorService txExecutor = Executors.newSingleThreadExecutor(r -> {
        Thread t = new Thread(r, "qp-ime-tx");
        t.setDaemon(true);
        return t;
    });

    private volatile boolean running = false;
    private volatile boolean imeActive = false;
    private Socket activeSocket = null;
    private OutputStream activeOut = null;
    private Thread rxThread = null;

    @Override
    public void onCreate() {
        super.onCreate();
        running = true;
        rxThread = new Thread(this::bridgeLoop, "qp-ime-rx");
        rxThread.setDaemon(true);
        rxThread.start();
    }

    @Override
    public void onDestroy() {
        running = false;
        updateImeActive(false);
        closeSocket();
        txExecutor.shutdownNow();
        super.onDestroy();
    }

    @Override
    public boolean onEvaluateInputViewShown() {
        // Never reserve screen space or draw an on-screen keyboard bar.
        return false;
    }

    @Override
    public boolean onEvaluateFullscreenMode() {
        return false;
    }

    @Override
    public View onCreateInputView() {
        View empty = new View(this);
        empty.setLayoutParams(new ViewGroup.LayoutParams(0, 0));
        empty.setBackgroundColor(Color.TRANSPARENT);
        return empty;
    }

    @Override
    public View onCreateExtractTextView() {
        return null;
    }

    @Override
    public void onComputeInsets(Insets outInsets) {
        super.onComputeInsets(outInsets);
        outInsets.contentTopInsets = 0;
        outInsets.visibleTopInsets = 0;
        outInsets.touchableInsets = Insets.TOUCHABLE_INSETS_REGION;
        outInsets.touchableRegion.setEmpty();
    }

    @Override
    public void onConfigureWindow(Window win, boolean isFullscreen, boolean isCandidatesOnly) {
        super.onConfigureWindow(win, false, true);
        if (win != null) {
            win.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
            win.setNavigationBarColor(Color.TRANSPARENT);
            if (Build.VERSION.SDK_INT >= 29) {
                win.setNavigationBarContrastEnforced(false);
            }
        }
    }

    @Override
    public void onStartInput(EditorInfo attribute, boolean restarting) {
        super.onStartInput(attribute, restarting);
        boolean editable = attribute != null && attribute.inputType != InputType.TYPE_NULL;
        updateImeActive(editable);
    }

    @Override
    public void onFinishInput() {
        super.onFinishInput();
        updateImeActive(false);
    }

    @Override
    public void onUnbindInput() {
        super.onUnbindInput();
        updateImeActive(false);
    }

    private void updateImeActive(boolean active) {
        boolean prev = imeActive;
        imeActive = active;
        if (prev != active) {
            sendImeStateAsync(active);
        }
    }

    private void sendImeStateAsync(boolean active) {
        final byte[] msg = (active ? "IME=1\n" : "IME=0\n").getBytes(StandardCharsets.US_ASCII);
        try {
            txExecutor.execute(() -> writeBytes(msg));
        } catch (Throwable ignored) {
        }
    }

    private void writeBytes(byte[] data) {
        synchronized (socketLock) {
            if (activeOut == null) {
                return;
            }
            try {
                activeOut.write(data);
                activeOut.flush();
            } catch (Throwable ignored) {
                closeSocketLocked();
            }
        }
    }

    private void closeSocket() {
        synchronized (socketLock) {
            closeSocketLocked();
        }
    }

    private void closeSocketLocked() {
        if (activeSocket != null) {
            try {
                activeSocket.close();
            } catch (Throwable ignored) {
            }
            activeSocket = null;
            activeOut = null;
        }
    }

    private void bridgeLoop() {
        while (running) {
            Socket sock = null;
            try {
                sock = new Socket();
                sock.connect(new InetSocketAddress(BRIDGE_HOST, BRIDGE_PORT), 2000);
                sock.setTcpNoDelay(true);
                OutputStream out = sock.getOutputStream();
                synchronized (socketLock) {
                    closeSocketLocked();
                    activeSocket = sock;
                    activeOut = out;
                }
                // Synchronize current editable state immediately on (re)connect.
                writeBytes((imeActive ? "IME=1\n" : "IME=0\n").getBytes(StandardCharsets.US_ASCII));

                BufferedReader reader = new BufferedReader(
                        new InputStreamReader(sock.getInputStream(), StandardCharsets.UTF_8));
                String line;
                while (running && (line = reader.readLine()) != null) {
                    if (line.startsWith("TEXT:")) {
                        handleTextCommand(line.substring(5));
                    }
                }
            } catch (Throwable ignored) {
            } finally {
                synchronized (socketLock) {
                    if (activeSocket == sock) {
                        closeSocketLocked();
                    } else if (sock != null) {
                        try {
                            sock.close();
                        } catch (Throwable ignored) {
                        }
                    }
                }
            }
            if (running) {
                try {
                    Thread.sleep(400);
                } catch (InterruptedException ignored) {
                    break;
                }
            }
        }
    }

    private void handleTextCommand(String b64) {
        final String text;
        try {
            byte[] raw = Base64.decode(b64, Base64.DEFAULT);
            text = new String(raw, StandardCharsets.UTF_8);
        } catch (Throwable ignored) {
            return;
        }
        if (text.isEmpty()) {
            return;
        }
        mainHandler.post(() -> {
            InputConnection ic = getCurrentInputConnection();
            if (ic != null) {
                ic.commitText(text, 1);
            }
        });
    }
}
