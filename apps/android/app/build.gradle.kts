plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "dev.openuu.app"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.openuu.app"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    // Robolectric, for the tests that need real views, a real main loop or real org.json.
    testOptions {
        unitTests {
            isIncludeAndroidResources = true
        }
    }
}

// Robolectric's Android jar comes through Gradle, which caches it. Left to itself, Robolectric downloads it while the
// tests run, and Maven Central answered that with HTTP 429 on CI.
val robolectricAndroid: Configuration by configurations.creating { isTransitive = false }

tasks.withType<Test>().configureEach {
    inputs.files(robolectricAndroid)
    doFirst {
        systemProperty("robolectric.offline", "true")
        systemProperty("robolectric.dependency.dir", robolectricAndroid.singleFile.parentFile)
    }
}

dependencies {
    // Built by `cargo xtask android` / `nsh component` as libs/nsh.aar
    implementation(fileTree(mapOf("dir" to "libs", "include" to listOf("*.aar"))))
    implementation("io.getstream:stream-webrtc-android:1.3.8")
    implementation("androidx.biometric:biometric:1.1.0")
    implementation("androidx.credentials:credentials:1.5.0")
    implementation("androidx.credentials:credentials-play-services-auth:1.5.0")
    implementation("androidx.fragment:fragment-ktx:1.8.5")
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
    implementation("org.bouncycastle:bcprov-jdk18on:1.79")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.robolectric:robolectric:4.14.1")
    // The jar Robolectric 4.14.1 runs SDK 35, the target SDK, on.
    robolectricAndroid("org.robolectric:android-all-instrumented:15-robolectric-12650502-i7")
}
