/*
 * Copyright (C) 2021 The Android Open Source Project
 * Licensed under the Apache License, Version 2.0.
 */
package android.content;

// Structured (recursive) AttributionSourceState — must match the platform layout
// (frameworks/native/libs/permission). A non-empty packageName + uid here is what
// unmutes the track: AudioFlinger's OpPlayAudioMonitor mutes whenever
// attributionSource.packageName is empty (Tracks.cpp checkPlayAudioForUsage:
// `hasAppOps = mPackageName.size() && checkAudioOp(...)==MODE_ALLOWED`). The
// self-referential `next` array is a recursive parcelable (needs the Box-array
// support in our rsbinder build).
parcelable AttributionSourceState {
    int pid = -1;
    int uid = -1;
    int deviceId = 0;
    @nullable @utf8InCpp String packageName;
    @nullable @utf8InCpp String attributionTag;
    @nullable IBinder token;
    @nullable @utf8InCpp String[] renouncedPermissions;
    AttributionSourceState[] next;
}
