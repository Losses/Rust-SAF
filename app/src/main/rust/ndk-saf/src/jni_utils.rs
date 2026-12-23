use std::sync::{Mutex, RwLock};

use jni::{
    objects::{GlobalRef, JClass, JMethodID, JObject, JString},
    AttachGuard, JNIEnv, JavaVM,
};
use log::{error, info};

// Thread-safe global state for ClassLoader caching and JavaVM storage.
static INIT_LOCK: Mutex<()> = Mutex::new(());
static CLASS_LOADER: RwLock<Option<GlobalRef>> = RwLock::new(None);
static LOAD_CLASS_METHOD: RwLock<Option<JMethodID>> = RwLock::new(None);
static JVM: RwLock<Option<&'static JavaVM>> = RwLock::new(None);

/// Normalize a class name to JNI internal format (`/`-separated), e.g.
/// `"android.app.ActivityThread"` -> `"android/app/ActivityThread"`.
pub(crate) fn normalize_to_jni_class_name(class_name: &str) -> String {
    class_name.replace('.', "/")
}

/// Normalize a class name to Java binary format (`.`-separated) required by
/// `ClassLoader.loadClass`, e.g.
/// `"androidx/documentfile/provider/DocumentFile"` ->
/// `"androidx.documentfile.provider.DocumentFile"`.
pub(crate) fn normalize_to_java_class_name(class_name: &str) -> String {
    class_name.replace('/', ".")
}

/// Return `true` when `class_name` belongs to Android/Java boot/framework
/// packages that can be resolved directly via JNI `env.find_class`.
///
/// Note that `androidx.*` classes are bundled in the app APK rather than the
/// boot classloader, so they return `false`.
pub(crate) fn is_boot_class_name(class_name: &str) -> bool {
    let jni_name = normalize_to_jni_class_name(class_name);
    const BOOT_PREFIXES: &[&str] = &[
        "java/",
        "javax/",
        "android/",
        "dalvik/",
        "org/json/",
        "org/xml/",
        "org/w3c/",
        "org/apache/http/",
    ];
    BOOT_PREFIXES
        .iter()
        .any(|prefix| jni_name.starts_with(prefix))
}

/// Format a Java exception class name and optional message into a diagnostic
/// string.
pub(crate) fn format_java_exception(class_name: Option<&str>, message: Option<&str>) -> String {
    let class_name = class_name.map(str::trim).filter(|s| !s.is_empty());
    let message = message.map(str::trim).filter(|s| !s.is_empty());

    match (class_name, message) {
        (Some(cls), Some(msg)) => format!("{cls}: {msg}"),
        (Some(cls), None) => cls.to_owned(),
        (None, Some(msg)) => format!("JavaException: {msg}"),
        (None, None) => "Unknown Java exception".to_owned(),
    }
}

/// Safely convert a nullable Java `String` object into `Option<String>`.
pub(crate) fn jstring_object_to_option(
    env: &mut JNIEnv,
    obj: JObject,
) -> Result<Option<String>, jni::errors::Error> {
    if obj.is_null() {
        return Ok(None);
    }
    let jstr = JString::from(obj);
    let rust_str = env.get_string(&jstr)?;
    Ok(Some(rust_str.to_string_lossy().into_owned()))
}

/// Initialize the ClassLoader cache with the app's ClassLoader and store the
/// JavaVM pointer for later thread attachments.
pub fn initialize_class_loader(
    vm: *mut JavaVM,
    env: &mut JNIEnv,
) -> Result<(), jni::errors::Error> {
    let _init_guard = INIT_LOCK
        .lock()
        .map_err(|_| jni::errors::Error::NullPtr("ClassLoader init lock poisoned"))?;

    // Store the JavaVM once if not already present.
    {
        let mut jvm_lock = JVM
            .write()
            .map_err(|_| jni::errors::Error::NullPtr("Failed to acquire JavaVM write lock"))?;
        if jvm_lock.is_none() {
            if vm.is_null() {
                return Err(jni::errors::Error::NullPtr("JavaVM pointer is null"));
            }
            let java_vm = unsafe { JavaVM::from_raw(vm as *mut jni::sys::JavaVM) }?;
            let static_vm = Box::leak(Box::new(java_vm));
            *jvm_lock = Some(static_vm);
            info!("JavaVM stored successfully");
        }
    }

    if is_class_loader_initialized() {
        return Ok(());
    }

    // Setup ClassLoader for proper class resolution from native threads.
    match setup_class_loader(env) {
        Ok((class_loader, load_class_method)) => {
            let mut cl_lock = CLASS_LOADER.write().map_err(|_| {
                jni::errors::Error::NullPtr("Failed to acquire ClassLoader write lock")
            })?;
            let mut lcm_lock = LOAD_CLASS_METHOD.write().map_err(|_| {
                jni::errors::Error::NullPtr("Failed to acquire loadClass method write lock")
            })?;
            *cl_lock = Some(class_loader);
            *lcm_lock = Some(load_class_method);
            info!("ClassLoader initialized successfully");
            Ok(())
        }
        Err(e) => {
            let exc = take_pending_exception(env);
            if let Some(description) = exc {
                error!("Failed to setup ClassLoader: {e:?} ({description})");
            } else {
                error!("Failed to setup ClassLoader: {e:?}");
            }
            Err(e)
        }
    }
}

/// Setup ClassLoader during initialization to cache for later use.
fn setup_class_loader(env: &mut JNIEnv) -> Result<(GlobalRef, JMethodID), jni::errors::Error> {
    // Boot/framework class: resolve directly via JNI FindClass.
    let activity_thread_class = env.find_class("android/app/ActivityThread")?;
    let activity_thread = env
        .call_static_method(
            &activity_thread_class,
            "currentActivityThread",
            "()Landroid/app/ActivityThread;",
            &[],
        )?
        .l()?;
    if activity_thread.is_null() {
        return Err(jni::errors::Error::NullPtr(
            "ActivityThread.currentActivityThread() returned null",
        ));
    }

    // Get the Application object.
    let application = env
        .call_method(
            &activity_thread,
            "getApplication",
            "()Landroid/app/Application;",
            &[],
        )?
        .l()?;
    if application.is_null() {
        return Err(jni::errors::Error::NullPtr(
            "ActivityThread.getApplication() returned null",
        ));
    }

    // Obtain the app ClassLoader directly from Context.getClassLoader().
    let class_loader_obj = env
        .call_method(
            &application,
            "getClassLoader",
            "()Ljava/lang/ClassLoader;",
            &[],
        )?
        .l()?;
    if class_loader_obj.is_null() {
        return Err(jni::errors::Error::NullPtr(
            "Application.getClassLoader() returned null",
        ));
    }

    let class_loader = env.new_global_ref(class_loader_obj)?;
    let class_loader_class = env.find_class("java/lang/ClassLoader")?;

    // Cache the public ClassLoader.loadClass(String) method ID.
    let load_class_method = env.get_method_id(
        &class_loader_class,
        "loadClass",
        "(Ljava/lang/String;)Ljava/lang/Class;",
    )?;

    Ok((class_loader, load_class_method))
}

/// Obtain an `AttachGuard` for the current thread using the `JavaVM` stored
/// during `JNI_OnLoad`.
///
/// Worker threads are attached permanently via
/// `attach_current_thread_permanently` the first time they are seen so `jni`
/// registers a thread-exit destructor to detach them cleanly on exit.
/// Subsequent calls find the thread already attached, so `attach_current_thread`
/// returns a nested `AttachGuard` that does not detach on drop, avoiding
/// per-call `AttachCurrentThread` / `DetachCurrentThread` (`Thread-<N>`) churn.
pub fn get_env() -> Result<AttachGuard<'static>, jni::errors::Error> {
    let jvm_lock = JVM
        .read()
        .map_err(|_| jni::errors::Error::NullPtr("Failed to acquire JavaVM read lock"))?;

    let java_vm = jvm_lock.as_ref().ok_or(jni::errors::Error::NullPtr(
        "JavaVM not initialized via JNI_OnLoad - ensure initialize_class_loader was called",
    ))?;

    if matches!(
        java_vm.get_env(),
        Err(jni::errors::Error::JniCall(
            jni::errors::JniError::ThreadDetached
        ))
    ) {
        if let Err(e) = java_vm.attach_current_thread_permanently() {
            error!("Failed to attach current thread permanently: {:?}", e);
            return Err(e);
        }
    }

    match java_vm.attach_current_thread() {
        Ok(guard) => Ok(guard),
        Err(e) => {
            error!("Failed to attach current thread: {:?}", e);
            Err(e)
        }
    }
}

/// Inspect and clear a pending Java exception on this thread, returning a
/// formatted `"<ClassName>: <message>"` diagnostic if one was pending.
///
/// Follows JNI safety rules strictly: checks for a pending exception, captures
/// the `Throwable`, clears the pending exception FIRST, and only then inspects
/// `getClass().getName()` and `getMessage()`. Any exception thrown while
/// inspecting the `Throwable` is also cleared.
pub fn take_pending_exception(env: &mut JNIEnv) -> Option<String> {
    match env.exception_check() {
        Ok(true) => {}
        _ => return None,
    }

    let throwable = match env.exception_occurred() {
        Ok(t) => t,
        Err(_) => {
            let _ = env.exception_clear();
            return Some(format_java_exception(None, None));
        }
    };

    // Must clear BEFORE invoking any JNI methods on `throwable`.
    let _ = env.exception_clear();

    if throwable.is_null() {
        return Some(format_java_exception(None, None));
    }

    let class_name = (|| -> Option<String> {
        let cls = env.get_object_class(&throwable).ok()?;
        let name_obj = env
            .call_method(&cls, "getName", "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        jstring_object_to_option(env, name_obj).ok().flatten()
    })();
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }

    let message = (|| -> Option<String> {
        let msg_obj = env
            .call_method(&throwable, "getMessage", "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        jstring_object_to_option(env, msg_obj).ok().flatten()
    })();
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }

    Some(format_java_exception(
        class_name.as_deref(),
        message.as_deref(),
    ))
}

/// Clear a Java exception left pending on this thread, logging its class and
/// message when available.
///
/// ART rethrows a pending exception when the native thread unwinds or detaches,
/// which aborts the whole process ("FATAL EXCEPTION: Thread-N"). Every failure
/// we are about to surface as `Err` must therefore be cleared first: a failed
/// file operation should degrade to an error, never kill the app.
pub fn clear_pending_exception(env: &mut JNIEnv) {
    if let Some(description) = take_pending_exception(env) {
        error!("Cleared pending Java exception: {description}");
    }
}

/// Resolve a Java class using an existing `JNIEnv`.
///
/// Boot/framework classes (`android/*`, `java/*`, etc.) are resolved directly
/// via JNI `env.find_class` with slash-separated internal names. App and
/// AndroidX classes are resolved via the cached app `ClassLoader.loadClass`
/// with dot-separated binary class names.
pub(crate) fn find_class_with_env<'local>(
    env: &mut JNIEnv<'local>,
    class_name: &str,
) -> Result<JClass<'local>, jni::errors::Error> {
    if is_boot_class_name(class_name) {
        let jni_name = normalize_to_jni_class_name(class_name);
        return env.find_class(&jni_name);
    }

    // A bare FindClass fallback is never acceptable for app/AndroidX classes:
    // on Rust-spawned threads it resolves through the boot classloader, which
    // cannot see app dex classes. Fail loudly so missing initialization
    // surfaces immediately.
    let class_loader_lock = CLASS_LOADER
        .read()
        .map_err(|_| jni::errors::Error::NullPtr("ClassLoader lock poisoned"))?;
    let class_loader = class_loader_lock
        .as_ref()
        .ok_or(jni::errors::Error::NullPtr(
            "App ClassLoader not initialized; initialize_class_loader must run first",
        ))?;

    let java_name = normalize_to_java_class_name(class_name);
    let class_name_jstring = env.new_string(&java_name)?;
    let class_obj = env
        .call_method(
            class_loader.as_obj(),
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[(&class_name_jstring).into()],
        )?
        .l()?;

    if class_obj.is_null() {
        return Err(jni::errors::Error::NullPtr(
            "ClassLoader.loadClass returned null",
        ));
    }

    Ok(JClass::from(class_obj))
}

/// Generic class finding function that resolves boot/framework classes via JNI
/// `FindClass` and app/AndroidX classes via the cached `ClassLoader.loadClass`.
pub fn find_class(class_name: &str) -> Result<JClass<'_>, jni::errors::Error> {
    let mut env_guard = get_env()?;
    let env = &mut *env_guard;

    match find_class_with_env(env, class_name) {
        Ok(class) => Ok(class),
        Err(err) => {
            let exc = take_pending_exception(env);
            if let Some(description) = exc {
                error!("find_class({class_name}) failed: {err:?} ({description})");
            } else {
                error!("find_class({class_name}) failed: {err:?}");
            }
            Err(err)
        }
    }
}

/// Cleanup function for global references and JavaVM (call when library unloads).
pub fn cleanup_class_loader() {
    if let Ok(mut class_loader_lock) = CLASS_LOADER.write() {
        if class_loader_lock.take().is_some() {
            // Global references are automatically cleaned up when dropped.
        }
    }

    if let Ok(mut load_class_method_lock) = LOAD_CLASS_METHOD.write() {
        *load_class_method_lock = None;
    }

    // Cleanup JavaVM reference (note: leaked memory won't be reclaimed).
    if let Ok(mut jvm_lock) = JVM.write() {
        *jvm_lock = None;
    }

    info!("ClassLoader and JavaVM cleanup completed");
}

/// Check if ClassLoader and JavaVM are properly initialized.
pub fn is_class_loader_initialized() -> bool {
    if let (Ok(class_loader_lock), Ok(load_class_method_lock), Ok(jvm_lock)) =
        (CLASS_LOADER.read(), LOAD_CLASS_METHOD.read(), JVM.read())
    {
        class_loader_lock.is_some() && load_class_method_lock.is_some() && jvm_lock.is_some()
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_slash_and_dot_class_names() {
        assert_eq!(
            normalize_to_jni_class_name("android.app.ActivityThread"),
            "android/app/ActivityThread"
        );
        assert_eq!(
            normalize_to_jni_class_name("android/app/ActivityThread"),
            "android/app/ActivityThread"
        );
        assert_eq!(
            normalize_to_java_class_name("androidx/documentfile/provider/DocumentFile"),
            "androidx.documentfile.provider.DocumentFile"
        );
        assert_eq!(
            normalize_to_java_class_name("androidx.documentfile.provider.TreeDocumentFile"),
            "androidx.documentfile.provider.TreeDocumentFile"
        );
        assert_eq!(
            normalize_to_java_class_name("android/provider/DocumentsContract$Document"),
            "android.provider.DocumentsContract$Document"
        );
    }

    #[test]
    fn distinguishes_boot_classes_from_app_and_androidx_classes() {
        assert!(is_boot_class_name("android/app/ActivityThread"));
        assert!(is_boot_class_name("android.app.ActivityThread"));
        assert!(is_boot_class_name("android/net/Uri"));
        assert!(is_boot_class_name("android/provider/DocumentsContract"));
        assert!(is_boot_class_name(
            "android/provider/DocumentsContract$Document"
        ));
        assert!(is_boot_class_name("java/lang/ClassLoader"));
        assert!(is_boot_class_name("java.lang.String"));
        assert!(is_boot_class_name("javax/net/ssl/SSLContext"));
        assert!(is_boot_class_name("dalvik/system/PathClassLoader"));

        // AndroidX and app classes MUST NOT be treated as boot classes.
        assert!(!is_boot_class_name(
            "androidx/documentfile/provider/DocumentFile"
        ));
        assert!(!is_boot_class_name(
            "androidx.documentfile.provider.TreeDocumentFile"
        ));
        assert!(!is_boot_class_name("com/example/app/MainActivity"));
        assert!(!is_boot_class_name("one.rachelt.rust_saf.MainActivity"));
    }

    #[test]
    fn formats_java_exception_diagnostics() {
        assert_eq!(
            format_java_exception(
                Some("java.lang.SecurityException"),
                Some("Permission Denial: reading provider")
            ),
            "java.lang.SecurityException: Permission Denial: reading provider"
        );
        assert_eq!(
            format_java_exception(Some("java.lang.NullPointerException"), None),
            "java.lang.NullPointerException"
        );
        assert_eq!(
            format_java_exception(Some("java.io.IOException"), Some("   ")),
            "java.io.IOException"
        );
        assert_eq!(
            format_java_exception(None, Some("disk full")),
            "JavaException: disk full"
        );
        assert_eq!(format_java_exception(None, None), "Unknown Java exception");
        assert_eq!(
            format_java_exception(Some(""), Some("")),
            "Unknown Java exception"
        );
    }
}
