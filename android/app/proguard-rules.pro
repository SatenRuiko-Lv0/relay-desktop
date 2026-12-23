# JNA (required by UniFFI 0.33.0)
-keep class com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure { *; }
-keepclassmembers class * implements com.sun.jna.Callback { *; }
-dontwarn com.sun.jna.**

# UniFFI generated bindings
-keep class uniffi.** { *; }
-keepclassmembers class uniffi.** { *; }

# DirectByteBuffer JNI bridge
-keep class com.remotedesktop.client.bridge.NativeVideoPull { *; }
