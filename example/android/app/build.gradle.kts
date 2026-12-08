plugins {
    id("com.android.application")
    // The Flutter Gradle Plugin must be applied after the Android and Kotlin Gradle plugins.
    id("dev.flutter.flutter-gradle-plugin")
}

android {
    namespace = "dev.photopress.photopress_example"
    compileSdk = 36
    ndkVersion = "27.2.12479018"

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    defaultConfig {
        // TODO: Specify your own unique Application ID (https://developer.android.com/studio/build/application-id.html).
        applicationId = "dev.photopress.photopress_example"
        // You can update the following values to match your application needs.
        // For more information, see: https://flutter.dev/to/review-gradle-config.
        minSdk = 24
        targetSdk = flutter.targetSdkVersion
        // Uses the version code from pubspec.yaml. When using split APKs, 1000 * ABI_VERSION
        // is added automatically by Flutter. (https://developer.android.com/studio/build/configure-apk-splits#configure-APK-versions)
        // You can force using the value of versionCode by specifying the `-P force-version-code-ignoring-abi=true`
        // flag during build.
        versionCode = flutter.versionCode
        versionName = flutter.versionName
    }

    buildTypes {
        release {
            // TODO: Add your own signing config for the release build.
            // Signing with the debug keys for now, so `flutter run --release` works.
            signingConfig = signingConfigs.getByName("debug")
        }
    }
}

// Release ships ARM only, per the design (arm64-v8a, armeabi-v7a), and only the ABIs Flutter
// was asked for (-Ptarget-platform). Third-party libs (jni) bring every ABI, so exclude the rest.
// Profile and debug builds keep x86_64 for the emulator.
val flutterToAbi = mapOf(
    "android-arm" to "armeabi-v7a",
    "android-arm64" to "arm64-v8a",
    "android-x64" to "x86_64",
)
val releaseAbis = ((project.findProperty("target-platform") as String?)
    ?.split(",")
    ?.mapNotNull { flutterToAbi[it.trim()] }
    ?: flutterToAbi.values.toList())
    .filter { it == "arm64-v8a" || it == "armeabi-v7a" }

androidComponents {
    onVariants(selector().withBuildType("release")) { variant ->
        listOf("arm64-v8a", "armeabi-v7a", "x86_64", "x86")
            .filter { it !in releaseAbis }
            .forEach { variant.packaging.jniLibs.excludes.add("**/$it/**") }
    }
}

kotlin {
    compilerOptions {
        jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17
    }
}

flutter {
    source = "../.."
}
