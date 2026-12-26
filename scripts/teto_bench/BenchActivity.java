package com.qemuplay.tetobench;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.util.Log;
import android.view.WindowManager;
import android.widget.TextView;
import java.io.File;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;

public class BenchActivity extends Activity {
    private static final String TAG = "TetoBench";
    private static volatile boolean sRunning = false;

    static {
        System.loadLibrary("tetobench");
    }

    public native String runSuite(String outPath, int iters);

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        setShowWhenLocked(true);
        setTurnScreenOn(true);

        final TextView tv = new TextView(this);
        tv.setText("TetoBench running...");
        tv.setTextSize(18.0f);
        tv.setPadding(32, 32, 32, 32);
        setContentView(tv);

        if (sRunning) {
            Log.i(TAG, "Suite already running; ignoring duplicate onCreate");
            return;
        }
        sRunning = true;

        Intent intent = getIntent();
        final int iters = intent != null ? intent.getIntExtra("iters", 5) : 5;
        String extraOut = intent != null ? intent.getStringExtra("out_path") : null;
        File extDir = getExternalFilesDir(null);
        final File fallbackFile = (extDir != null)
                ? new File(extDir, "teto_bench_result.json")
                : new File(getFilesDir(), "teto_bench_result.json");
        final String targetPath = (extraOut != null && !extraOut.isEmpty())
                ? extraOut
                : fallbackFile.getAbsolutePath();

        Thread worker = new Thread(new Runnable() {
            @Override
            public void run() {
                try {
                    Log.i(TAG, "Launching native suite iters=" + iters + " out=" + targetPath);
                    final String json = runSuite(targetPath, iters);
                    writeFallback(fallbackFile, json);
                    emitJsonToLogcat(json);
                    Log.i(TAG, "TETO_BENCH_ACTIVITY_COMPLETE file=" + fallbackFile.getAbsolutePath());
                    runOnUiThread(new Runnable() {
                        @Override
                        public void run() {
                            tv.setText("TetoBench complete (" + json.length() + " bytes)");
                        }
                    });
                } catch (Throwable t) {
                    Log.e(TAG, "TETO_BENCH_ERROR: " + Log.getStackTraceString(t));
                } finally {
                    sRunning = false;
                }
            }
        }, "teto-bench-worker");
        worker.start();
    }

    private static void writeFallback(File file, String content) {
        try {
            File parent = file.getParentFile();
            if (parent != null && !parent.exists()) {
                parent.mkdirs();
            }
            try (FileOutputStream fos = new FileOutputStream(file, false)) {
                fos.write(content.getBytes(StandardCharsets.UTF_8));
                fos.flush();
            }
        } catch (Throwable t) {
            Log.w(TAG, "Failed writing fallback JSON to " + file + ": " + t);
        }
    }

    private static void emitJsonToLogcat(String json) {
        Log.i(TAG, "TETO_BENCH_JSON_BEGIN");
        final int chunkSize = 900;
        for (int off = 0; off < json.length(); off += chunkSize) {
            int end = Math.min(json.length(), off + chunkSize);
            Log.i(TAG, "TETO_BENCH_JSON_CHUNK:" + json.substring(off, end));
        }
        Log.i(TAG, "TETO_BENCH_JSON_END");
    }
}
