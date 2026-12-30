import { T, useGT } from "gt-react";
import { EraserIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState, type MouseEvent } from "react";

import { Button } from "../ui/button";
import { Input } from "../ui/input";

export interface ImageAnnotationPin {
  readonly id: string;
  readonly xPercent: number;
  readonly yPercent: number;
  readonly note: string;
}

export interface ImageAnnotationOverlayProps {
  readonly src: string;
  readonly alt: string;
  readonly annotations: ReadonlyArray<ImageAnnotationPin>;
  readonly onChange: (annotations: ReadonlyArray<ImageAnnotationPin>) => void;
}

/**
 * Click-to-pin image annotation overlay attached to images before sending.
 */
export function ImageAnnotationOverlay(props: ImageAnnotationOverlayProps) {
  const gt = useGT();
  const [draftPos, setDraftPos] = useState<{ x: number; y: number } | null>(null);
  const [draftNote, setDraftNote] = useState("");

  const handleImageClick = (event: MouseEvent<HTMLDivElement>) => {
    const rect = event.currentTarget.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const x = Math.min(100, Math.max(0, ((event.clientX - rect.left) / rect.width) * 100));
    const y = Math.min(100, Math.max(0, ((event.clientY - rect.top) / rect.height) * 100));
    setDraftPos({ x, y });
    setDraftNote("");
  };

  const commitPin = () => {
    if (!draftPos) return;
    const note = draftNote.trim();
    if (!note) return;
    const pin: ImageAnnotationPin = {
      id: `pin:${Date.now()}-${Math.random().toString(16).slice(2)}`,
      xPercent: Math.round(draftPos.x * 10) / 10,
      yPercent: Math.round(draftPos.y * 10) / 10,
      note,
    };
    props.onChange([...props.annotations, pin]);
    setDraftPos(null);
    setDraftNote("");
  };

  return (
    <div data-image-annotation-overlay className="flex flex-col gap-2">
      <div
        role="button"
        tabIndex={0}
        aria-label={gt`Click image to add annotation`}
        onClick={handleImageClick}
        onKeyDown={(event) => {
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            setDraftPos({ x: 50, y: 50 });
          }
        }}
        className="relative cursor-crosshair overflow-hidden rounded-lg border border-border bg-muted/20"
      >
        <img src={props.src} alt={props.alt} className="block max-h-96 w-full object-contain" />
        {props.annotations.map((pin, index) => (
          <span
            key={pin.id}
            aria-label={pin.note}
            className="absolute flex size-5 -translate-x-1/2 -translate-y-1/2 items-center justify-center rounded-full bg-primary font-semibold text-2xs text-primary-foreground shadow-sm"
            style={{ left: `${pin.xPercent}%`, top: `${pin.yPercent}%` }}
          >
            {index + 1}
          </span>
        ))}
        {draftPos ? (
          <span
            className="absolute size-3 -translate-x-1/2 -translate-y-1/2 rounded-full border-2 border-primary bg-background"
            style={{ left: `${draftPos.x}%`, top: `${draftPos.y}%` }}
          />
        ) : null}
      </div>

      {draftPos ? (
        <div className="flex items-center gap-2">
          <Input
            value={draftNote}
            onChange={(event) => setDraftNote(event.currentTarget.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                commitPin();
              } else if (event.key === "Escape") {
                setDraftPos(null);
              }
            }}
            placeholder={gt`Annotation note…`}
            size="sm"
            className="flex-1"
          />
          <Button type="button" size="sm" onClick={commitPin}>
            <PlusIcon className="me-1 size-3.5" />
            <T>Add</T>
          </Button>
          <Button type="button" variant="ghost" size="sm" onClick={() => setDraftPos(null)}>
            <T>Cancel</T>
          </Button>
        </div>
      ) : null}

      {props.annotations.length > 0 ? (
        <div className="flex flex-col gap-1">
          {props.annotations.map((pin, index) => (
            <div
              key={pin.id}
              className="flex items-center justify-between gap-2 rounded border border-border/70 bg-card px-2 py-1 text-xs"
            >
              <span className="truncate text-foreground">
                <span className="me-1.5 font-semibold text-primary">#{index + 1}</span>
                {pin.note}
              </span>
              <Button
                type="button"
                variant="ghost"
                size="icon-xs"
                aria-label={gt`Remove annotation`}
                onClick={() => props.onChange(props.annotations.filter((p) => p.id !== pin.id))}
              >
                <Trash2Icon className="size-3" />
              </Button>
            </div>
          ))}
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => props.onChange([])}
            className="self-end"
          >
            <EraserIcon className="me-1 size-3.5" />
            <T>Clear all</T>
          </Button>
        </div>
      ) : null}
    </div>
  );
}
