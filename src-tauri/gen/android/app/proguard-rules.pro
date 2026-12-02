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

# The Rust JNI bridge resolves this class and its native methods by name.
-keep class org.lampa.player.NativePlayerBridge {
    *;
}

# Rust resolves the Kotlin player entry points by class and method name.
-keep class org.lampa.player.NativePlayer
-keepclassmembers class org.lampa.player.NativePlayer {
    public static void initialize(android.content.Context);
    public static java.lang.String command(java.lang.String);
    public static java.lang.String status();
    public static java.lang.String capabilities();
}

# SMBJ/DCERPC and Mbassy reference optional Java EE/RMI/JGSS APIs that are
# not part of Android. Keep their code; only suppress R8 missing-class checks.
-dontwarn java.rmi.UnmarshalException
-dontwarn javax.el.BeanELResolver
-dontwarn javax.el.ELContext
-dontwarn javax.el.ELResolver
-dontwarn javax.el.ExpressionFactory
-dontwarn javax.el.FunctionMapper
-dontwarn javax.el.ValueExpression
-dontwarn javax.el.VariableMapper
-dontwarn org.ietf.jgss.GSSContext
-dontwarn org.ietf.jgss.GSSCredential
-dontwarn org.ietf.jgss.GSSException
-dontwarn org.ietf.jgss.GSSManager
-dontwarn org.ietf.jgss.GSSName
-dontwarn org.ietf.jgss.Oid