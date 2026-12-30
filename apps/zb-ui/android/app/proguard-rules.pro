# Keep ZeroBound Android native zero-copy host & JNI entry points.
-keep class com.zerobound.client.MainActivity {
    native <methods>;
}
-keep class com.zerobound.client.** { *; }

# Keep Flutter embedding & Flutter Rust Bridge v2 runtime hooks.
-keep class io.flutter.app.** { *; }
-keep class io.flutter.plugin.** { *; }
-keep class io.flutter.embedding.** { *; }
-dontwarn com.google.android.play.core.**
-keepattributes *Annotation*,Signature,InnerClasses,EnclosingMethod
