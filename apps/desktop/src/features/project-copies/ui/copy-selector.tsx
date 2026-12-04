import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import * as m from "@/paraglide/messages.js";
import type { CopyChoice } from "../model/copies";

/** Only an explicit choice changes the copy of this window. */
export function CopySelector({
  choices,
  selected,
  onSelect,
  compact = false,
}: {
  choices: readonly CopyChoice[];
  selected: string;
  onSelect: (key: string) => void;
  compact?: boolean;
}) {
  return (
    <Select value={selected} onValueChange={onSelect}>
      <SelectTrigger
        size="sm"
        aria-label={m.project_copies_switch()}
        className={compact ? "max-w-32" : "w-full"}
      >
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        <SelectGroup>
          {choices.map((choice) => (
            <SelectItem
              key={choice.key}
              value={choice.key}
              disabled={!choice.project || choice.project.status !== "ready"}
            >
              {choice.machineName}
            </SelectItem>
          ))}
        </SelectGroup>
      </SelectContent>
    </Select>
  );
}
