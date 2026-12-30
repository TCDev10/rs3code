import { T, useGT } from "gt-react";
import { PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";

import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { Switch } from "../ui/switch";

export interface ManagedSkillEntry {
  readonly id: string;
  readonly name: string;
  readonly source: string;
  readonly enabled: boolean;
}

export interface SkillManagerSectionProps {
  readonly skills: ReadonlyArray<ManagedSkillEntry>;
  readonly onToggle: (id: string, enabled: boolean) => void;
  readonly onInstall: (name: string, source: string) => void;
  readonly onRemove: (id: string) => void;
}

/**
 * Skill manager section in Settings for listing, toggling, installing, and removing skills.
 */
export function SkillManagerSection(props: SkillManagerSectionProps) {
  const gt = useGT();
  const [name, setName] = useState("");
  const [source, setSource] = useState("");

  const handleInstall = () => {
    const trimmedName = name.trim();
    const trimmedSource = source.trim();
    if (!trimmedName || !trimmedSource) return;
    props.onInstall(trimmedName, trimmedSource);
    setName("");
    setSource("");
  };

  return (
    <section
      data-skill-manager-settings
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
    >
      <div>
        <h3 className="font-medium text-sm text-foreground">
          <T>Skills</T>
        </h3>
        <p className="text-xs text-muted-foreground">
          <T>Enable, disable, or install reusable agent skills.</T>
        </p>
      </div>

      <div className="flex flex-wrap items-center gap-2 rounded-md border border-border/70 bg-muted/30 p-3">
        <Input
          value={name}
          onChange={(event) => setName(event.currentTarget.value)}
          placeholder={gt`Skill name`}
          size="sm"
          className="w-40"
        />
        <Input
          value={source}
          onChange={(event) => setSource(event.currentTarget.value)}
          placeholder={gt`Local path or package source`}
          size="sm"
          className="flex-1"
        />
        <Button
          type="button"
          size="sm"
          disabled={name.trim().length === 0 || source.trim().length === 0}
          onClick={handleInstall}
        >
          <PlusIcon className="me-1 size-3.5" />
          <T>Install</T>
        </Button>
      </div>

      {props.skills.length === 0 ? (
        <p className="text-xs text-muted-foreground">
          <T>No custom skills installed yet.</T>
        </p>
      ) : (
        <ul className="flex flex-col gap-2">
          {props.skills.map((skill) => (
            <li
              key={skill.id}
              className="flex items-center justify-between gap-3 rounded-md border border-border/70 bg-background px-3 py-2"
            >
              <div className="min-w-0 flex-1">
                <div className="truncate font-medium text-xs text-foreground">{skill.name}</div>
                <div className="truncate font-mono text-2xs text-muted-foreground">
                  {skill.source}
                </div>
              </div>
              <div className="flex shrink-0 items-center gap-2">
                <Switch
                  checked={skill.enabled}
                  aria-label={gt`Toggle skill`}
                  onCheckedChange={(checked) => props.onToggle(skill.id, Boolean(checked))}
                />
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  aria-label={gt`Remove skill`}
                  onClick={() => props.onRemove(skill.id)}
                >
                  <Trash2Icon className="size-3.5" />
                </Button>
              </div>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
