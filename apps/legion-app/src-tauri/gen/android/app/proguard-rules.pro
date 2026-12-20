# Preserve @JavascriptInterface entry points used for feeding WindowInsets into the WebView.
-keepattributes *Annotation*
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}

# Preserve the in-app updater Tauri plugin, its invoke argument model, and its install receiver.
-keep class com.x1f4r.legion.AppUpdaterPlugin { *; }
-keep class com.x1f4r.legion.InstallApkArgs { *; }
-keep class com.x1f4r.legion.UpdateInstallReceiver { *; }

# ML Kit (pulled in by tauri-plugin-barcode-scanner) discovers its ComponentRegistrar classes from
# manifest metadata and creates them through their no-arg constructors. firebase-components
# 16.1.0's consumer rule keeps only the class names, so R8 full mode drops the constructors, ML Kit
# never registers SharedPrefManager, and the first analyzed camera frame crashes the app with a
# NullPointerException in InputImage.fromMediaImage.
-keep class * implements com.google.firebase.components.ComponentRegistrar {
    public <init>();
}
