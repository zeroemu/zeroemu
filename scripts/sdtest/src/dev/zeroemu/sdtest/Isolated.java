package dev.zeroemu.sdtest;

import android.app.Service;
import android.content.Intent;
import android.os.Binder;
import android.os.IBinder;
import android.os.Process;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.util.Log;

/** Logs whether an isolated process, whose uid is its own, may make network sockets, and the error if not. */
public class Isolated extends Service {
    @Override
    public IBinder onBind(Intent i) {
        Log.i("sdtest-net", "isolated uid " + Process.myUid() + " tcp " + socket(OsConstants.AF_INET, OsConstants.SOCK_STREAM)
                + " udp6 " + socket(OsConstants.AF_INET6, OsConstants.SOCK_DGRAM));
        return new Binder();
    }

    private static String socket(int family, int type) {
        try {
            Os.close(Os.socket(family, type, 0));
            return "ok";
        } catch (ErrnoException e) {
            return OsConstants.errnoName(e.errno);
        }
    }
}
