# Add project specific ProGuard rules here.
# You can control the set of applied configuration files using the
# proguardFiles setting in build.gradle.
#
# For more details, see
#   http://developer.android.com/guide/developing/tools/proguard.html

# If your project uses WebView with JS, uncomment the following
# and specify the fully qualified class name to the JavaScript interface
# class:
#-keepclassmembers class fqcn.of.javascript.interface.for.webview {
#   public *;
#}

# Uncomment this to preserve the line number information for
# debugging stack traces.
#-keepattributes SourceFile,LineNumberTable

# If you keep the line number information, uncomment this to
# hide the original source file name.
#-renamesourcefileattribute SourceFile
# Поигрулькины: методы MainActivity.AndroidBridge вызывает интерфейс
# (window.PoigrulkinyAndroid) — оптимизатор не должен их удалять.
-keepattributes InnerClasses
-keep public class io.github.addfsw.poigrulkiny.MainActivity$AndroidBridge {
    @android.webkit.JavascriptInterface public <methods>;
}
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}

# JNI-методы (CameraCapture.nativeCameraFrame, PresenceService.nativeInspectEnvelope,
# PresenceService.nativeDeclineChannelCall) должны сохранять классы и методы в R8.
-keepclasseswithmembers,includedescriptorclasses class * {
    native <methods>;
}
