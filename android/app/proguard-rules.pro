# Preserve runtime annotations for reflection / UniFFI / JNA
-keepattributes *Annotation*,RuntimeVisibleAnnotations

# JNA (required by UniFFI 0.33.0)
-keep class com.sun.jna.** { *; }
-keep class * extends com.sun.jna.Structure { *; }
-keepclassmembers class * extends com.sun.jna.Structure { *; }
-keepclassmembers class * implements com.sun.jna.Callback { *; }
-dontwarn com.sun.jna.**

# UniFFI generated bindings
-keep class uniffi.** { *; }
-keepclassmembers class uniffi.** { *; }

# DirectByteBuffer JNI bridge
-keep class com.remotedesktop.client.bridge.NativeVideoPull { *; }

# Root Host daemon invoked by class name via app_process
-keep class com.remotedesktop.client.host.RootHostDaemon { *; }
-keep class com.remotedesktop.client.host.RootHostDaemon$** { *; }
-keep class com.remotedesktop.client.host.HostProtocolCodec { *; }
-keep class com.remotedesktop.client.host.HostProtocolCodec$** { *; }
