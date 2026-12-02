use crate::system::validation::ExternalTarget;
use jni::errors::Error as JniError;
use jni::objects::{JClass, JObject, JString, JValue};
use jni::sys::jobject;
use jni::{JNIEnv, JavaVM};
use std::mem::ManuallyDrop;

fn clear_exception(env: &JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn jni_error(env: &JNIEnv, error: JniError) -> String {
    clear_exception(env);
    format!("Android intent: {error}")
}

fn checked<T>(result: Result<T, JniError>, env: &mut JNIEnv) -> Result<T, String> {
    let value = result.map_err(|error| jni_error(env, error))?;
    if env
        .exception_check()
        .map_err(|error| jni_error(env, error))?
    {
        clear_exception(env);
        return Err("Android отклонил intent".to_owned());
    }
    Ok(value)
}

fn string_object<'local>(env: &mut JNIEnv<'local>, value: &str) -> Result<JString<'local>, String> {
    checked(env.new_string(value), env)
}

fn put_text_extra(
    env: &mut JNIEnv,
    intent: &JObject,
    name: &str,
    value: &str,
) -> Result<(), String> {
    let name = string_object(env, name)?;
    let value = string_object(env, value)?;
    checked(
        env.call_method(
            intent,
            "putExtra",
            "(Ljava/lang/String;Ljava/lang/CharSequence;)Landroid/content/Intent;",
            &[JValue::Object(&name), JValue::Object(&value)],
        ),
        env,
    )?;
    Ok(())
}

fn add_flags(env: &mut JNIEnv, intent: &JObject, flags: i32) -> Result<(), String> {
    checked(
        env.call_method(
            intent,
            "addFlags",
            "(I)Landroid/content/Intent;",
            &[JValue::Int(flags)],
        ),
        env,
    )?;
    Ok(())
}

fn set_action(env: &mut JNIEnv, intent: &JObject, action: &str) -> Result<(), String> {
    let action = string_object(env, action)?;
    checked(
        env.call_method(
            intent,
            "setAction",
            "(Ljava/lang/String;)Landroid/content/Intent;",
            &[JValue::Object(&action)],
        ),
        env,
    )?;
    Ok(())
}

fn set_type(env: &mut JNIEnv, intent: &JObject, mime_type: &str) -> Result<(), String> {
    let mime_type = string_object(env, mime_type)?;
    checked(
        env.call_method(
            intent,
            "setType",
            "(Ljava/lang/String;)Landroid/content/Intent;",
            &[JValue::Object(&mime_type)],
        ),
        env,
    )?;
    Ok(())
}

fn set_open_data(
    env: &mut JNIEnv,
    intent: &JObject,
    uri: &JObject,
    mime_type: Option<&str>,
) -> Result<(), String> {
    if let Some(mime_type) = mime_type.filter(|value| !value.is_empty()) {
        let mime_type = string_object(env, mime_type)?;
        checked(
            env.call_method(
                intent,
                "setDataAndType",
                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;",
                &[JValue::Object(uri), JValue::Object(&mime_type)],
            ),
            env,
        )?;
    } else {
        checked(
            env.call_method(
                intent,
                "setData",
                "(Landroid/net/Uri;)Landroid/content/Intent;",
                &[JValue::Object(uri)],
            ),
            env,
        )?;
    }
    Ok(())
}

fn grant_content_access(
    env: &mut JNIEnv,
    context: &JObject,
    intent: &JObject,
    intent_class: &JClass,
    uri: &JObject,
) -> Result<(), String> {
    let resolver = checked(
        env.call_method(
            context,
            "getContentResolver",
            "()Landroid/content/ContentResolver;",
            &[],
        ),
        env,
    )?
    .l()
    .map_err(|error| format!("Android JNI: {error}"))?;
    let label = string_object(env, "Lampa")?;
    let clip_class = checked(env.find_class("android/content/ClipData"), env)?;
    let clip = checked(
        env.call_static_method(
            &clip_class,
            "newUri",
            "(Landroid/content/ContentResolver;Ljava/lang/CharSequence;Landroid/net/Uri;)Landroid/content/ClipData;",
            &[
                JValue::Object(&resolver),
                JValue::Object(&label),
                JValue::Object(uri),
            ],
        ),
        env,
    )?
    .l()
    .map_err(|error| format!("Android JNI: {error}"))?;
    checked(
        env.call_method(
            intent,
            "setClipData",
            "(Landroid/content/ClipData;)V",
            &[JValue::Object(&clip)],
        ),
        env,
    )?;
    let grant = checked(
        env.get_static_field(intent_class, "FLAG_GRANT_READ_URI_PERMISSION", "I"),
        env,
    )?
    .i()
    .map_err(|error| format!("Android JNI: {error}"))?;
    add_flags(env, intent, grant)
}

fn launch_in_frame(
    env: &mut JNIEnv,
    context_reference: jobject,
    target: &ExternalTarget,
    share: bool,
    mime_type: Option<&str>,
) -> Result<(), String> {
    // SAFETY: ndk_context supplies a live reference. It is borrowed only to create
    // our own frame-local reference and is never deleted by this wrapper.
    let context_source = ManuallyDrop::new(unsafe { JObject::from_raw(context_reference) });
    let context = checked(env.new_local_ref(&*context_source), env)?;
    let intent_class = checked(env.find_class("android/content/Intent"), env)?;
    let uri_class = checked(env.find_class("android/net/Uri"), env)?;
    let normalized = target.normalized();
    let target_string = string_object(env, &normalized)?;
    let uri = checked(
        env.call_static_method(
            &uri_class,
            "parse",
            "(Ljava/lang/String;)Landroid/net/Uri;",
            &[JValue::Object(&target_string)],
        ),
        env,
    )?
    .l()
    .map_err(|error| format!("Android JNI: {error}"))?;
    let intent = checked(env.new_object(&intent_class, "()V", &[]), env)?;

    if share && !target.is_content() {
        set_action(env, &intent, "android.intent.action.SEND")?;
        put_text_extra(env, &intent, "android.intent.extra.TEXT", &normalized)?;
        set_type(env, &intent, "text/plain")?;
    } else {
        let action_name = if share {
            "android.intent.action.SEND"
        } else {
            "android.intent.action.VIEW"
        };
        set_action(env, &intent, action_name)?;
        if share {
            let extra_name = string_object(env, "android.intent.extra.STREAM")?;
            checked(
                env.call_method(
                    &intent,
                    "putExtra",
                    "(Ljava/lang/String;Landroid/os/Parcelable;)Landroid/content/Intent;",
                    &[JValue::Object(&extra_name), JValue::Object(&uri)],
                ),
                env,
            )?;
            set_type(
                env,
                &intent,
                mime_type.unwrap_or("application/octet-stream"),
            )?;
        } else {
            let mime_type = if target.is_content() {
                Some(mime_type.unwrap_or("*/*"))
            } else {
                mime_type
            };
            set_open_data(env, &intent, &uri, mime_type)?;
        }
        if target.is_content() {
            grant_content_access(env, &context, &intent, &intent_class, &uri)?;
        }
    }

    let new_task = checked(
        env.get_static_field(&intent_class, "FLAG_ACTIVITY_NEW_TASK", "I"),
        env,
    )?
    .i()
    .map_err(|error| format!("Android JNI: {error}"))?;
    add_flags(env, &intent, new_task)?;

    let launch_intent = if share {
        let title = string_object(env, "Поделиться через")?;
        checked(
            env.call_static_method(
                &intent_class,
                "createChooser",
                "(Landroid/content/Intent;Ljava/lang/CharSequence;)Landroid/content/Intent;",
                &[JValue::Object(&intent), JValue::Object(&title)],
            ),
            env,
        )?
        .l()
        .map_err(|error| format!("Android JNI: {error}"))?
    } else {
        intent
    };
    checked(
        env.call_method(
            &context,
            "startActivity",
            "(Landroid/content/Intent;)V",
            &[JValue::Object(&launch_intent)],
        ),
        env,
    )?;
    Ok(())
}

pub(crate) fn launch(
    target: &ExternalTarget,
    share: bool,
    mime_type: Option<&str>,
) -> Result<(), String> {
    let android_context = ndk_context::android_context();
    if android_context.vm().is_null() || android_context.context().is_null() {
        return Err("Android context недоступен".to_owned());
    }
    let vm = unsafe { JavaVM::from_raw(android_context.vm().cast()) }
        .map_err(|error| format!("Android VM: {error}"))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| format!("Android JNI: {error}"))?;
    checked(env.push_local_frame(32), &mut env)?;
    let result = launch_in_frame(
        &mut env,
        android_context.context() as jobject,
        target,
        share,
        mime_type,
    );
    // SAFETY: launch_in_frame has returned, so none of this frame's local
    // references are used after pop_local_frame frees them.
    let popped = unsafe { env.pop_local_frame(&JObject::null()) };
    match result {
        Ok(()) => checked(popped, &mut env).map(|_| ()),
        Err(error) => {
            let _ = checked(popped, &mut env);
            Err(error)
        }
    }
}
