package dev.zeroemu.sdtest;

import android.app.Activity;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.os.Bundle;
import android.os.IBinder;
import android.util.Log;
import java.io.File;
import java.io.FileOutputStream;

/**
 * Writes a file into its external files directory (/sdcard/Android/data/<pkg>/files) and logs the outcome, then
 * starts the isolated service.
 */
public class Main extends Activity {
    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        try {
            File dir = getExternalFilesDir(null);
            File f = new File(dir, "hello.txt");
            try (FileOutputStream out = new FileOutputStream(f)) {
                out.write(("written by uid " + android.os.Process.myUid() + "\n").getBytes());
            }
            Log.i("sdtest", "wrote " + f + " " + f.length());
        } catch (Exception e) {
            Log.e("sdtest", "failed", e);
        }
        // The application's context: the activity's binding would go with it.
        getApplicationContext().bindService(new Intent(this, Isolated.class), new ServiceConnection() {
            @Override
            public void onServiceConnected(ComponentName n, IBinder b) {}

            @Override
            public void onServiceDisconnected(ComponentName n) {}
        }, Context.BIND_AUTO_CREATE);
        finish();
    }
}
