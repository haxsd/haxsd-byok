import { cloneElement, useCallback, useEffect, useId, useRef, useState, type FocusEventHandler, type PointerEventHandler, type ReactElement } from "react";
import { useTooltip, type TooltipAnchor, type TooltipPlacement } from "./Tooltip";

function anchorFor(element: HTMLElement): TooltipAnchor {
  return { contextElement: element, getBoundingClientRect: () => element.getBoundingClientRect() };
}

type TriggerProps = {
  "aria-describedby"?: string;
  onPointerEnter?: PointerEventHandler<HTMLElement>;
  onPointerMove?: PointerEventHandler<HTMLElement>;
  onPointerLeave?: PointerEventHandler<HTMLElement>;
  onPointerDown?: PointerEventHandler<HTMLElement>;
  onFocus?: FocusEventHandler<HTMLElement>;
  onBlur?: FocusEventHandler<HTMLElement>;
};

export function TooltipTrigger({ label, placement = "top", children }: { label: string; placement?: TooltipPlacement; children: ReactElement<TriggerProps> }) {
  const { show: showTooltip, hide: hideTooltip } = useTooltip();
  const [anchor, setAnchor] = useState<TooltipAnchor | null>(null);
  const anchorRef = useRef<TooltipAnchor | null>(null);
  const tooltipId = useId();

  const hide = useCallback(() => {
    anchorRef.current = null;
    setAnchor(null);
    hideTooltip();
  }, [hideTooltip]);

  const showFor = (element: HTMLElement) => {
    if (anchorRef.current) return;
    const nextAnchor = anchorFor(element);
    anchorRef.current = nextAnchor;
    setAnchor(nextAnchor);
    showTooltip(nextAnchor, tooltipId, label, placement);
  };

  useEffect(() => {
    if (!anchor) return;
    const close = (event: KeyboardEvent) => { if (event.key === "Escape") hide(); };
    document.addEventListener("keydown", close);
    return () => document.removeEventListener("keydown", close);
  }, [anchor, hide]);

  const trigger = cloneElement(children, {
    "aria-describedby": [children.props["aria-describedby"], anchor ? tooltipId : null].filter(Boolean).join(" ") || undefined,
    onPointerEnter: (event) => {
      children.props.onPointerEnter?.(event);
      if (event.pointerType !== "touch" && event.buttons === 0) {
        showFor(event.currentTarget);
      }
    },
    onPointerMove: (event) => {
      children.props.onPointerMove?.(event);
      if (event.pointerType !== "touch" && event.buttons === 0) {
        showFor(event.currentTarget);
      }
    },
    onPointerLeave: (event) => {
      children.props.onPointerLeave?.(event);
      hide();
    },
    onPointerDown: (event) => {
      children.props.onPointerDown?.(event);
      hide();
    },
    onFocus: (event) => {
      children.props.onFocus?.(event);
      if (event.currentTarget.matches(":focus-visible")) {
        showFor(event.currentTarget);
      } else {
        anchorRef.current = null;
        setAnchor(null);
      }
    },
    onBlur: (event) => {
      children.props.onBlur?.(event);
      hide();
    },
  });

  return trigger;
}
