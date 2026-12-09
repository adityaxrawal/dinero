'use client';

/**
 * Renders the live toast queue into its viewport.
 *
 * Mounted once near the root. Subscribes to the toast store and renders whatever
 * it currently holds, so any code anywhere can raise a toast by calling
 * `toast()` without needing a reference to this component.
 *
 * It is mounted outside the RouterProvider (so toasts also show on screens that
 * render before the router), which is why links are plain hash hrefs: a
 * react-router <Link> here has no router context and crashes the whole app.
 */
import { useToast } from '@/hooks/use-toast';
import {
  Toast,
  ToastClose,
  ToastDescription,
  ToastProvider,
  ToastTitle,
  ToastViewport,
  ToastAction,
} from '@/components/ui/toast';

/** Renders the live toast queue into its viewport. */
export function Toaster() {
  const { toasts } = useToast();

  return (
    <ToastProvider>
      {toasts.map(function ({
        id,
        title,
        description,
        action,
        actionTo,
        actionLabel,
        onAction,
        severity,
        ...props
      }) {
        return (
          <Toast
            key={id}
            {...props}
            variant={props.variant ?? (severity === 'error' ? 'destructive' : 'default')}
          >
            <div className="grid gap-1">
              {title && <ToastTitle>{title}</ToastTitle>}
              {description && <ToastDescription>{description}</ToastDescription>}
            </div>
            {actionTo && actionLabel ? (
              <ToastAction altText={actionLabel} asChild>
                <a href={`#${actionTo}`}>{actionLabel}</a>
              </ToastAction>
            ) : onAction && actionLabel ? (
              <ToastAction altText={actionLabel} onClick={onAction}>
                {actionLabel}
              </ToastAction>
            ) : (
              action
            )}
            <ToastClose />
          </Toast>
        );
      })}
      <ToastViewport />
    </ToastProvider>
  );
}
