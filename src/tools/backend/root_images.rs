//! Bounded original-byte acquisition for a granted attached-root image.

use super::*;

const SOURCE_WINDOW: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: String,
}

pub(super) struct RootImagePlan {
    root_id: Uuid,
    target: Target,
    source_not_after: std::time::Instant,
}

impl RootImagePlan {
    pub(super) fn prepare(
        inner: &Inner,
        root_id: Uuid,
        arguments: &Value,
        source: RootImageSourceGate<'_>,
    ) -> Result<Self, ToolError> {
        if root_id.is_nil() || !arguments.is_object() {
            return Err(format_err("invalid_root_arguments"));
        }
        let args: Arguments = decode(arguments)?;
        let image = crate::images::ImageSource { path: args.path };
        image.validate().map_err(format_err)?;
        let source_not_after = source
            .not_after
            .min(std::time::Instant::now() + SOURCE_WINDOW);
        validate(source.check, source.cancel, source_not_after)?;
        let target = inner.resolve(inner.relative(&image.path)?, false)?;
        validate(source.check, source.cancel, source_not_after)?;
        Ok(Self {
            root_id,
            target,
            source_not_after,
        })
    }

    pub(super) fn binding(&self) -> Value {
        json!({"root_id":self.root_id,"target":target_binding(&self.target)})
    }
}

fn validate(
    check: &CheckRootImage,
    cancel: &CancellationToken,
    deadline: std::time::Instant,
) -> Result<(), ToolError> {
    let window = || {
        if cancel.is_cancelled() {
            Err(err("cancelled"))
        } else if std::time::Instant::now() >= deadline {
            Err(err("timeout"))
        } else {
            Ok(())
        }
    };
    window()?;
    check()?;
    window()
}

impl Inner {
    pub(super) async fn read_root_image(
        self: Arc<Self>,
        plan: RootImagePlan,
        options: RootImageExecution,
    ) -> Result<Vec<u8>, ToolError> {
        let RootImageExecution {
            cancel,
            start,
            check,
            run_not_after,
            workspace,
        } = options;
        let cancel = cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let worker_cancel = cancel.clone();
        let operation = tokio::spawn(async move {
            let target = plan.target;
            let deadline = plan.source_not_after.min(run_not_after);
            let clock = Instant::from_std(deadline);
            let lock = target_lock(&target)?;
            let guard = tokio::select! { biased;
                _ = worker_cancel.cancelled() => return Err(err("cancelled")),
                _ = tokio::time::sleep_until(clock) => return Err(err("timeout")),
                guard = lock.lock_owned() => guard,
            };
            let validate_cancel = worker_cancel.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                // Keep the path lock and workspace lease through the actual read.
                let _guard = guard;
                let _workspace = workspace;
                let current = || validate(&check, &validate_cancel, deadline);
                current()?;
                self.verify(&target, false)?;
                current()?;
                start()?;
                current()?;
                let dir = self.verify(&target, false)?;
                current()?;
                let bound = self
                    .settings
                    .max_file_bytes
                    .min(crate::images::MAX_IMAGE_BYTES);
                let mut file = open_existing(&self, &dir, &target, bound)?;
                current()?;
                self.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                current()?;
                #[cfg(test)]
                self.record_content_read();
                let (bytes, _) = snapshot_with_preflight(
                    &mut file,
                    bound,
                    current,
                    #[cfg(test)]
                    None,
                )?;
                current()?;
                self.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                current()?;
                self.verify(&target, false)?;
                current()?;
                Ok::<_, ToolError>(bytes)
            });
            let read = tokio::select! { biased;
                _ = worker_cancel.cancelled() => Err(err("cancelled")),
                _ = tokio::time::sleep_until(clock) => Err(err("timeout")),
                result = &mut worker => Ok(result),
            };
            match read {
                Ok(result) => result.map_err(|_| err("worker_lost"))?,
                Err(error) => {
                    worker_cancel.cancel();
                    worker.abort();
                    let _ = worker.await;
                    Err(error)
                }
            }
        });
        operation.await.map_err(|_| err("worker_lost"))?
    }
}
