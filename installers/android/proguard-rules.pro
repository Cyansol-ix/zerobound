# ZeroBound Android Release R8 / ProGuard Rules (com.zerobound.client)
# Preserves JNI native symbols, Flutter Rust Bridge v2 bindings, and zero-copy SurfaceView video/input bridges.

-optimizationpasses 5
-allowaccessmodification
-dontusemixedcaseclassnames
-keepattributes Signature,InnerClasses,EnclosingMethod,RuntimeVisibleAnnotations

# Preserve all JNI native methods and classes holding native bindings
-keepclasseswithmembernames,includedescriptorclasses class * {
    native <methods>;
}

# Preserve Flutter embedding and plugin lifecycle hooks
-keep class io.flutter.app.** { *; }
-keep class io.flutter.plugin.** { *; }
-keep class io.flutter.util.** { *; }
-keep class io.flutter.view.** { *; }
-keep class io.flutter.embedding.** { *; }

# Preserve ZeroBound Android entrypoints, native SurfaceView video bridge, and HUD/input JNI classes
-keep class com.zerobound.client.MainActivity { *; }
-keep class com.zerobound.client.bridge.** { *; }
-keep class com.zerobound.client.frb.** { *; }
-keep class com.zerobound.client.video.** { *; }
-keep class com.zerobound.client.input.** { *; }
-keep class com.zerobound.client.hud.** { *; }

# Preserve Flutter Rust Bridge v2 / FFI callback & annotation targets
-keep class org.mozilla.rust.** { *; }
-keep @androidx.annotation.Keep class * { *; }
-keepclassmembers class * {
    @androidx.annotation.Keep *;
}

# Strip verbose/debug logs in release builds while preserving warnings and errors
-assumenosideeffects class android.util.Log {
    public static int v(...);
    public static int d(...);
}
