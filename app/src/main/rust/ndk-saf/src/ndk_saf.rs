use std::{
    fs::File,
    os::{fd::FromRawFd, unix::io::RawFd},
};

use crate::jni_utils::{
    find_class_with_env, get_env, jstring_object_to_option, take_pending_exception,
};
use anyhow::{anyhow, Result};
use jni::{
    objects::{GlobalRef, JObject, JValueGen},
    JNIEnv,
};
use log::info;

// Android File struct definition
//
// Deliberately holds no JNI handle: all fields are plain Rust data, and any
// operation that needs the Java-side DocumentFile re-resolves it from `url`
// within its own attach window. GlobalRefs therefore never escape a call, so
// they cannot end up dropped on a detached thread.
#[derive(Debug, Clone)]
pub struct AndroidFile {
    pub filename: String, // File name
    pub size: usize,      // File size in bytes, behavior undefined for directories
    pub path: String,     // Path (not valid path, only for display)
    pub url: String,      // Content URI (use THIS to obtain the AndroidFile object again)
    pub is_dir: bool,     // Is the file a directory
}

// Android File system features
pub trait AndroidFileOps {
    fn open(&self, open_mode: &str) -> Result<File>;
    fn list_files(&self) -> Result<Vec<AndroidFile>>;
    fn create_file(&self, mime_type: &str, file_name: &str) -> Result<AndroidFile>;
    fn create_directory(&self, dir_name: &str) -> Result<AndroidFile>;
    fn remove_file(&self) -> Result<bool>;
}

/// Attach a captured Java exception diagnostic to an `anyhow::Error` so
/// callers see the real Java exception class and message instead of a generic
/// JNI error.
pub(crate) fn attach_exception_context(
    err: anyhow::Error,
    java_exception: Option<String>,
) -> anyhow::Error {
    match java_exception {
        Some(exc) => err.context(format!("Java exception: {exc}")),
        None => err,
    }
}

/// Convert a nullable Java metadata string (`DocumentFile.getName()`,
/// `Uri.getPath()`, nullable cursor columns) into a `String`, defaulting to an
/// empty string when Java returned `null`.
pub(crate) fn resolve_nullable_string(value: Option<String>) -> String {
    value.unwrap_or_default()
}

/// Safely convert a Java `long` file size into `usize`, clamping negative
/// sentinel values (such as `-1`) to `0`.
pub(crate) fn sanitize_file_size(raw_size: i64) -> usize {
    usize::try_from(raw_size).unwrap_or(0)
}

/// Return `true` when `parent_uri` already represents `input_uri` (i.e. a tree
/// root URI whose resolved document URI starts with the input tree URI).
pub(crate) fn should_use_parent_document_file(parent_uri: &str, input_uri: &str) -> bool {
    parent_uri.starts_with(input_uri)
}

/// Format an `EXTRA_ERROR` directory listing failure message.
pub(crate) fn format_provider_listing_error(error_message: Option<&str>) -> String {
    match error_message.map(str::trim).filter(|s| !s.is_empty()) {
        Some(msg) => format!("Document provider reported a directory listing error: {msg}"),
        None => "Document provider reported a directory listing error".to_owned(),
    }
}

/// Run a fallible JNI operation and ensure any pending Java exception is
/// inspected, cleared, and attached to the returned error before returning to
/// the caller.
fn run_with_jni_exception_handling<T, F>(env: &mut JNIEnv, op: F) -> Result<T>
where
    F: FnOnce(&mut JNIEnv) -> Result<T>,
{
    match op(env) {
        Ok(val) => Ok(val),
        Err(err) => {
            let java_exc = take_pending_exception(env);
            Err(attach_exception_context(err, java_exc))
        }
    }
}

fn get_global_context(env: &mut JNIEnv) -> Result<GlobalRef> {
    // Boot/framework class: resolve directly via JNI env.find_class.
    let activity_thread = env.find_class("android/app/ActivityThread")?;
    let current_activity_thread = env
        .call_static_method(
            &activity_thread,
            "currentActivityThread",
            "()Landroid/app/ActivityThread;",
            &[],
        )?
        .l()?;
    if current_activity_thread.is_null() {
        return Err(anyhow!(
            "ActivityThread.currentActivityThread() returned null"
        ));
    }

    let application = env
        .call_method(
            current_activity_thread,
            "getApplication",
            "()Landroid/app/Application;",
            &[],
        )?
        .l()?;
    if application.is_null() {
        return Err(anyhow!("ActivityThread.getApplication() returned null"));
    }

    Ok(env.new_global_ref(application)?)
}

/// Resolve a content URL into a DocumentFile Java object. The returned JObject
/// is a local reference tied to the caller's attach window: the caller must
/// hold an `AttachGuard` (obtained via `get_env`) and finish using the object
/// before that guard is dropped.
fn document_file_from_url<'local>(env: &mut JNIEnv<'local>, url: &str) -> Result<JObject<'local>> {
    let context = get_global_context(env)?;

    // Convert Rust string to Java string, and parse it as a URI.
    let url_str = env.new_string(url)?;
    let uri = env
        .call_static_method(
            "android/net/Uri",
            "parse",
            "(Ljava/lang/String;)Landroid/net/Uri;",
            &[JValueGen::Object(&url_str)],
        )?
        .l()?;
    if uri.is_null() {
        return Err(anyhow!("Uri.parse() returned null for URL: {url}"));
    }

    // Get the parent DocumentFile. Resolve the AndroidX class through the
    // cached app ClassLoader using ClassLoader.loadClass with dot notation.
    let document_file_class =
        find_class_with_env(env, "androidx.documentfile.provider.DocumentFile")?;
    let parent = env
        .call_static_method(
            &document_file_class,
            "fromTreeUri",
            "(Landroid/content/Context;Landroid/net/Uri;)Landroidx/documentfile/provider/DocumentFile;",
            &[JValueGen::Object(context.as_obj()), JValueGen::Object(&uri)],
        )?
        .l()?;
    if parent.is_null() {
        return Err(anyhow!(
            "DocumentFile.fromTreeUri() returned null for URL: {url}"
        ));
    }

    // Check if parent URI starts with the input URI, in which case we can use
    // the parent directly.
    let parent_uri = env
        .call_method(&parent, "getUri", "()Landroid/net/Uri;", &[])?
        .l()?;
    if parent_uri.is_null() {
        return Err(anyhow!("Parent DocumentFile.getUri() returned null"));
    }

    let parent_uri_str = env
        .call_method(&parent_uri, "toString", "()Ljava/lang/String;", &[])?
        .l()?;
    let input_uri_str = env
        .call_method(&uri, "toString", "()Ljava/lang/String;", &[])?
        .l()?;

    let parent_str = jstring_object_to_option(env, parent_uri_str)?
        .ok_or_else(|| anyhow!("Parent DocumentFile URI toString() returned null"))?;
    let input_str = jstring_object_to_option(env, input_uri_str)?
        .ok_or_else(|| anyhow!("Input URI toString() returned null"))?;

    if should_use_parent_document_file(&parent_str, &input_str) {
        return Ok(parent);
    }

    // Otherwise, create a TreeDocumentFile pointing to the child document.
    let tree_document_file_class =
        find_class_with_env(env, "androidx.documentfile.provider.TreeDocumentFile")?;
    let document_file = env.new_object(
        tree_document_file_class,
        "(Landroidx/documentfile/provider/DocumentFile;Landroid/content/Context;Landroid/net/Uri;)V",
        &[
            JValueGen::Object(&parent),
            JValueGen::Object(context.as_obj()),
            JValueGen::Object(&uri),
        ],
    )?;
    if document_file.is_null() {
        return Err(anyhow!(
            "Failed to construct TreeDocumentFile for URL: {url}"
        ));
    }

    Ok(document_file)
}

fn from_document_file_with_env(env: &mut JNIEnv, document_file: &JObject) -> Result<AndroidFile> {
    if document_file.is_null() {
        return Err(anyhow!("The provided DocumentFile object is null"));
    }

    // Obtain file name (DocumentFile.getName() is @Nullable).
    let name_obj = env
        .call_method(document_file, "getName", "()Ljava/lang/String;", &[])?
        .l()?;
    let filename = resolve_nullable_string(jstring_object_to_option(env, name_obj)?);

    // Obtain file size.
    let raw_size = env.call_method(document_file, "length", "()J", &[])?.j()?;
    let size = sanitize_file_size(raw_size);

    // Obtain file path and url.
    let uri = env
        .call_method(document_file, "getUri", "()Landroid/net/Uri;", &[])?
        .l()?;
    if uri.is_null() {
        return Err(anyhow!("DocumentFile.getUri() returned null"));
    }

    let path_obj = env
        .call_method(&uri, "getPath", "()Ljava/lang/String;", &[])?
        .l()?;
    let path = resolve_nullable_string(jstring_object_to_option(env, path_obj)?);

    let url_obj = env
        .call_method(&uri, "toString", "()Ljava/lang/String;", &[])?
        .l()?;
    let url = jstring_object_to_option(env, url_obj)?
        .ok_or_else(|| anyhow!("DocumentFile URI toString() returned null"))?;

    // Check if the URL points to a directory.
    let is_dir = env
        .call_method(document_file, "isDirectory", "()Z", &[])?
        .z()?;

    // Construct AndroidFile struct. No JNI handle is stored on the struct: the
    // DocumentFile is re-resolved from `url` by the operations that need it.
    Ok(AndroidFile {
        filename,
        size,
        path,
        url,
        is_dir,
    })
}

/// Create an AndroidFile object from a content tree URL obtained from Storage Access Framework (SAF).
pub fn from_tree_url(url: &str) -> Result<AndroidFile> {
    info!("Creating AndroidFile object from URL: {}", url);
    let mut env_guard = get_env()?;
    let env = &mut *env_guard;

    run_with_jni_exception_handling(env, |env| {
        let document_file = document_file_from_url(env, url)?;
        from_document_file_with_env(env, &document_file)
    })
}

/// Create an AndroidFile object from a DocumentFile Java object.
pub fn from_document_file(document_file: &JObject) -> Result<AndroidFile> {
    info!(
        "Creating AndroidFile object from DocumentFile object: {:?}",
        document_file
    );
    if document_file.is_null() {
        return Err(anyhow!("The provided DocumentFile object is null"));
    }

    let mut env_guard = get_env()?;
    let env = &mut *env_guard;

    run_with_jni_exception_handling(env, |env| from_document_file_with_env(env, document_file))
}

pub fn open_content_url(url: &str, open_mode: &str) -> Result<File> {
    info!("Opening file url: {}, with mode: {}", url, open_mode);

    let mut env_guard = get_env()?;
    let env = &mut *env_guard;

    run_with_jni_exception_handling(env, |env| {
        let context = get_global_context(env)?;

        // Get ContentResolver object from Context.
        let content_resolver = env
            .call_method(
                context.as_obj(),
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )?
            .l()?;
        if content_resolver.is_null() {
            return Err(anyhow!("Context.getContentResolver() returned null"));
        }

        // Convert URI string to Java Uri object, open mode to Java string.
        let url_str = env.new_string(url)?;
        let uri = env
            .call_static_method(
                "android/net/Uri",
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[JValueGen::Object(&url_str)],
            )?
            .l()?;
        if uri.is_null() {
            return Err(anyhow!("Uri.parse() returned null for URL: {url}"));
        }
        let mode_str = env.new_string(open_mode)?;

        // Open the file descriptor and detach it.
        let parcel_fd = env
            .call_method(
                content_resolver,
                "openFileDescriptor",
                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
                &[JValueGen::Object(&uri), JValueGen::Object(&mode_str)],
            )?
            .l()?;
        if parcel_fd.is_null() {
            return Err(anyhow!(
                "ContentResolver.openFileDescriptor() returned null for URL: {url}"
            ));
        }

        let fd = env.call_method(parcel_fd, "detachFd", "()I", &[])?.i()? as RawFd;

        // Validate file descriptor before creating File object.
        if fd < 0 {
            return Err(anyhow!("Invalid file descriptor: {}", fd));
        }

        // Create a new file from the validated file descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        Ok(file)
    })
}

impl AndroidFileOps for AndroidFile {
    /// Open the file represented by the AndroidFile object with the specified open mode.
    /// The "open_mode" str corresponds to that in Android ContentResolver.openFileDescriptor method,
    /// which can be "r", "w", "wt", "wa", "rw" or "rwt". Please note that there is <b>no</b> standard
    /// behavior for each mode, and the behavior may vary among different Android versions and file
    /// providers. For example, "w" may truncate the file or not, so it is recommended to specify the
    /// mode explicitly.
    /// Furthermore, "rw" mode requires an on-disk file that supports seeking, while "r" mode and "w"
    /// mode can be used to read or write to a pipe or socket, respectively.
    fn open(&self, open_mode: &str) -> Result<File> {
        // No, you would not want to use this method to open a directory
        if self.is_dir {
            return Err(anyhow!("The provided URL points to a directory"));
        }

        open_content_url(&self.url, open_mode)
    }

    /// List files in the directory represented by the AndroidFile object. If the object does not
    /// represent a tree directory, an error will be returned.
    fn list_files(&self) -> Result<Vec<AndroidFile>> {
        if !self.is_dir {
            return Err(anyhow!("The provided URL does not point to a directory"));
        }
        info!("Listing files in directory: {}", self.url);

        let mut env_guard = get_env()?;
        let env = &mut *env_guard;

        run_with_jni_exception_handling(env, |env| {
            let context = get_global_context(env)?;

            // Get ContentResolver.
            let content_resolver = env
                .call_method(
                    context.as_obj(),
                    "getContentResolver",
                    "()Landroid/content/ContentResolver;",
                    &[],
                )?
                .l()?;
            if content_resolver.is_null() {
                return Err(anyhow!("Context.getContentResolver() returned null"));
            }

            // Parse parent URI from self.url.
            let parent_uri_str = env.new_string(&self.url)?;
            let parent_uri = env
                .call_static_method(
                    "android/net/Uri",
                    "parse",
                    "(Ljava/lang/String;)Landroid/net/Uri;",
                    &[JValueGen::Object(&parent_uri_str)],
                )?
                .l()?;
            if parent_uri.is_null() {
                return Err(anyhow!("Uri.parse() returned null for URL: {}", self.url));
            }

            let documents_contract_class = "android/provider/DocumentsContract";
            // Get document ID of parent URI.
            let parent_document_id = env
                .call_static_method(
                    documents_contract_class,
                    "getDocumentId",
                    "(Landroid/net/Uri;)Ljava/lang/String;",
                    &[JValueGen::Object(&parent_uri)],
                )?
                .l()?;
            if parent_document_id.is_null() {
                return Err(anyhow!(
                    "DocumentsContract.getDocumentId() returned null for URL: {}",
                    self.url
                ));
            }

            // Build children URI.
            let children_uri = env
                .call_static_method(
                    documents_contract_class,
                    "buildChildDocumentsUriUsingTree",
                    "(Landroid/net/Uri;Ljava/lang/String;)Landroid/net/Uri;",
                    &[
                        JValueGen::Object(&parent_uri),
                        JValueGen::Object(&parent_document_id),
                    ],
                )?
                .l()?;
            if children_uri.is_null() {
                return Err(anyhow!(
                    "DocumentsContract.buildChildDocumentsUriUsingTree() returned null"
                ));
            }

            // Define projection.
            let document_class = "android/provider/DocumentsContract$Document";
            let column_document_id = env
                .get_static_field(document_class, "COLUMN_DOCUMENT_ID", "Ljava/lang/String;")?
                .l()?;
            let column_display_name = env
                .get_static_field(document_class, "COLUMN_DISPLAY_NAME", "Ljava/lang/String;")?
                .l()?;
            let column_size = env
                .get_static_field(document_class, "COLUMN_SIZE", "Ljava/lang/String;")?
                .l()?;
            let column_mime_type = env
                .get_static_field(document_class, "COLUMN_MIME_TYPE", "Ljava/lang/String;")?
                .l()?;

            let projection = env.new_object_array(4, "java/lang/String", JObject::null())?;
            env.set_object_array_element(&projection, 0, column_document_id)?;
            env.set_object_array_element(&projection, 1, column_display_name)?;
            env.set_object_array_element(&projection, 2, column_size)?;
            env.set_object_array_element(&projection, 3, column_mime_type)?;

            // Query.
            let cursor = env
                .call_method(
                    &content_resolver,
                    "query",
                    "(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;",
                    &[
                        JValueGen::Object(&children_uri),
                        JValueGen::Object(&projection),
                        JValueGen::Object(&JObject::null()),
                        JValueGen::Object(&JObject::null()),
                        JValueGen::Object(&JObject::null()),
                    ],
                )?
                .l()?;

            anyhow::ensure!(
                !cursor.is_null(),
                "Document provider returned no directory cursor"
            );

            let listing = run_with_jni_exception_handling(env, |env| {
                let extras = env
                    .call_method(&cursor, "getExtras", "()Landroid/os/Bundle;", &[])?
                    .l()?;
                if !extras.is_null() {
                    let loading_key = env
                        .get_static_field(
                            documents_contract_class,
                            "EXTRA_LOADING",
                            "Ljava/lang/String;",
                        )?
                        .l()?;
                    let loading = env
                        .call_method(
                            &extras,
                            "getBoolean",
                            "(Ljava/lang/String;)Z",
                            &[(&loading_key).into()],
                        )?
                        .z()?;
                    anyhow::ensure!(!loading, "Document provider is still loading the directory");

                    let error_key = env
                        .get_static_field(
                            documents_contract_class,
                            "EXTRA_ERROR",
                            "Ljava/lang/String;",
                        )?
                        .l()?;
                    let error = env
                        .call_method(
                            &extras,
                            "getString",
                            "(Ljava/lang/String;)Ljava/lang/String;",
                            &[(&error_key).into()],
                        )?
                        .l()?;
                    if !error.is_null() {
                        let error_msg = jstring_object_to_option(env, error)?;
                        return Err(anyhow!(format_provider_listing_error(error_msg.as_deref())));
                    }
                }

                let mime_type_dir = env
                    .get_static_field(document_class, "MIME_TYPE_DIR", "Ljava/lang/String;")?
                    .l()?;
                let mut files = Vec::new();

                // Iterate through the cursor inside a per-row JNI local frame
                // so large directories do not exhaust the local reference table.
                while env.call_method(&cursor, "moveToNext", "()Z", &[])?.z()? {
                    let entry = env.with_local_frame(32, |env| -> Result<AndroidFile> {
                        let doc_id_obj = env
                            .call_method(
                                &cursor,
                                "getString",
                                "(I)Ljava/lang/String;",
                                &[JValueGen::Int(0)],
                            )?
                            .l()?;
                        if doc_id_obj.is_null() {
                            return Err(anyhow!("Cursor returned null document ID"));
                        }

                        let filename_obj = env
                            .call_method(
                                &cursor,
                                "getString",
                                "(I)Ljava/lang/String;",
                                &[JValueGen::Int(1)],
                            )?
                            .l()?;
                        let filename =
                            resolve_nullable_string(jstring_object_to_option(env, filename_obj)?);

                        let raw_size = env
                            .call_method(&cursor, "getLong", "(I)J", &[JValueGen::Int(2)])?
                            .j()?;
                        let size = sanitize_file_size(raw_size);

                        let mime_type_obj = env
                            .call_method(
                                &cursor,
                                "getString",
                                "(I)Ljava/lang/String;",
                                &[JValueGen::Int(3)],
                            )?
                            .l()?;

                        // Build child URI.
                        let child_uri = env
                            .call_static_method(
                                documents_contract_class,
                                "buildDocumentUriUsingTree",
                                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/net/Uri;",
                                &[
                                    JValueGen::Object(&parent_uri),
                                    JValueGen::Object(&doc_id_obj),
                                ],
                            )?
                            .l()?;
                        if child_uri.is_null() {
                            return Err(anyhow!(
                                "DocumentsContract.buildDocumentUriUsingTree() returned null"
                            ));
                        }

                        // Get path and url from child URI.
                        let path_obj = env
                            .call_method(&child_uri, "getPath", "()Ljava/lang/String;", &[])?
                            .l()?;
                        let path =
                            resolve_nullable_string(jstring_object_to_option(env, path_obj)?);

                        let url_obj = env
                            .call_method(&child_uri, "toString", "()Ljava/lang/String;", &[])?
                            .l()?;
                        let url = jstring_object_to_option(env, url_obj)?
                            .ok_or_else(|| anyhow!("Child URI toString() returned null"))?;

                        // Check if it's a directory (guard nullable MIME type).
                        let is_dir = if mime_type_obj.is_null() {
                            false
                        } else {
                            env.call_method(
                                &mime_type_dir,
                                "equals",
                                "(Ljava/lang/Object;)Z",
                                &[JValueGen::Object(&mime_type_obj)],
                            )?
                            .z()?
                        };

                        Ok(AndroidFile {
                            filename,
                            size,
                            path,
                            url,
                            is_dir,
                        })
                    })?;
                    files.push(entry);
                }

                Ok(files)
            });

            let closed = run_with_jni_exception_handling(env, |env| {
                env.call_method(&cursor, "close", "()V", &[])?.v()?;
                Ok(())
            });

            let mut files = listing?;
            closed?;

            // Sort files by name.
            files.sort_by(|a, b| a.filename.cmp(&b.filename));

            Ok(files)
        })
    }

    /// Create a new file in the directory represented by the AndroidFile object.
    /// If self does not represent a directory, an error will be returned. <br />
    /// PARAMS: MIME type and file name.
    /// The MIME type should be a valid MIME type string, and the file name should not contain any
    /// path separator. When MIME type and extension in file name mismatch, a correct extension will
    /// be appended (thus it is recommended not to include extension).
    /// When names collide, a number will be appended. <br />
    /// RETURNS: A new AndroidFile object representing the newly created file. <br />
    fn create_file(&self, mime_type: &str, file_name: &str) -> Result<AndroidFile> {
        if !self.is_dir {
            return Err(anyhow!("The provided URL does not point to a directory"));
        }
        info!(
            "Creating file named {} with MIME type {} in directory: {}",
            file_name, mime_type, self.url
        );

        let mut env_guard = get_env()?;
        let env = &mut *env_guard;

        run_with_jni_exception_handling(env, |env| {
            let document_file = document_file_from_url(env, &self.url)?;

            let mime_type_str = env.new_string(mime_type)?;
            let file_name_str = env.new_string(file_name)?;

            let new_file = env
                .call_method(
                    &document_file,
                    "createFile",
                    "(Ljava/lang/String;Ljava/lang/String;)Landroidx/documentfile/provider/DocumentFile;",
                    &[
                        JValueGen::Object(&mime_type_str),
                        JValueGen::Object(&file_name_str),
                    ],
                )?
                .l()?;
            if new_file.is_null() {
                return Err(anyhow!(
                    "DocumentFile.createFile() returned null for '{file_name}'"
                ));
            }

            from_document_file_with_env(env, &new_file)
        })
    }

    /// Create a new directory in the directory represented by the AndroidFile object.
    /// If self does not represent a directory, an error will be returned. <br />
    /// PARAMS: Directory name. When names collide, the file name will be appended with a number. <br />
    /// RETURNS: A new AndroidFile object representing the newly created directory. <br />
    fn create_directory(&self, dir_name: &str) -> Result<AndroidFile> {
        if !self.is_dir {
            return Err(anyhow!("The provided URL does not point to a directory"));
        }
        info!(
            "Creating directory named {} in directory: {}",
            dir_name, self.url
        );

        let mut env_guard = get_env()?;
        let env = &mut *env_guard;

        run_with_jni_exception_handling(env, |env| {
            let document_file = document_file_from_url(env, &self.url)?;
            let file_name_str = env.new_string(dir_name)?;

            let new_dir = env
                .call_method(
                    &document_file,
                    "createDirectory",
                    "(Ljava/lang/String;)Landroidx/documentfile/provider/DocumentFile;",
                    &[JValueGen::Object(&file_name_str)],
                )?
                .l()?;
            if new_dir.is_null() {
                return Err(anyhow!(
                    "DocumentFile.createDirectory() returned null for '{dir_name}'"
                ));
            }

            from_document_file_with_env(env, &new_dir)
        })
    }

    /// Remove the file or directory represented by the AndroidFile object. If the object represents
    /// a directory, the directory will be removed recursively. The method will return true if the
    /// file or directory is removed successfully, or false if the file or directory does not exist.
    fn remove_file(&self) -> Result<bool> {
        let mut env_guard = get_env()?;
        let env = &mut *env_guard;

        run_with_jni_exception_handling(env, |env| {
            let document_file = document_file_from_url(env, &self.url)?;
            let result = env.call_method(&document_file, "delete", "()Z", &[])?.z()?;
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attaches_java_exception_context_without_swallowing_details() {
        let base = anyhow!("Java exception was thrown");
        let enriched = attach_exception_context(
            base,
            Some("java.lang.SecurityException: Permission Denial".to_owned()),
        );
        let rendered = format!("{enriched:#}");
        assert!(rendered.contains("java.lang.SecurityException: Permission Denial"));
        assert!(rendered.contains("Java exception was thrown"));

        let unchanged = attach_exception_context(anyhow!("plain error"), None);
        assert_eq!(unchanged.to_string(), "plain error");
    }

    #[test]
    fn resolves_nullable_metadata_strings() {
        assert_eq!(resolve_nullable_string(None), "");
        assert_eq!(
            resolve_nullable_string(Some("track.flac".to_owned())),
            "track.flac"
        );
    }

    #[test]
    fn sanitizes_negative_and_valid_file_sizes() {
        assert_eq!(sanitize_file_size(-1), 0);
        assert_eq!(sanitize_file_size(i64::MIN), 0);
        assert_eq!(sanitize_file_size(0), 0);
        assert_eq!(sanitize_file_size(4096), 4096);
    }

    #[test]
    fn detects_parent_vs_child_document_uris() {
        let root_input = "content://com.android.externalstorage.documents/tree/primary%3AMusic";
        let root_parent = "content://com.android.externalstorage.documents/tree/primary%3AMusic/document/primary%3AMusic";
        let child_input = "content://com.android.externalstorage.documents/tree/primary%3AMusic/document/primary%3AMusic%2Fsong.mp3";

        assert!(should_use_parent_document_file(root_parent, root_input));
        assert!(!should_use_parent_document_file(root_parent, child_input));
    }

    #[test]
    fn formats_provider_listing_errors() {
        assert_eq!(
            format_provider_listing_error(Some("Backend offline")),
            "Document provider reported a directory listing error: Backend offline"
        );
        assert_eq!(
            format_provider_listing_error(Some("  ")),
            "Document provider reported a directory listing error"
        );
        assert_eq!(
            format_provider_listing_error(None),
            "Document provider reported a directory listing error"
        );
    }

    #[test]
    fn rejects_invalid_directory_and_file_operations_before_jni() {
        let dir = AndroidFile {
            filename: "Music".to_owned(),
            size: 0,
            path: "/tree/primary:Music".to_owned(),
            url: "content://example/tree/primary%3AMusic".to_owned(),
            is_dir: true,
        };
        let open_err = dir.open("r").unwrap_err();
        assert!(open_err.to_string().contains("points to a directory"));

        let file = AndroidFile {
            filename: "song.flac".to_owned(),
            size: 1024,
            path: "/tree/primary:Music/song.flac".to_owned(),
            url: "content://example/tree/primary%3AMusic/document/song.flac".to_owned(),
            is_dir: false,
        };
        assert!(file
            .list_files()
            .unwrap_err()
            .to_string()
            .contains("does not point to a directory"));
        assert!(file
            .create_file("audio/flac", "new.flac")
            .unwrap_err()
            .to_string()
            .contains("does not point to a directory"));
        assert!(file
            .create_directory("sub")
            .unwrap_err()
            .to_string()
            .contains("does not point to a directory"));
    }
}
