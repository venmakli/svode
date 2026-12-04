import { Download, LoaderCircle } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import * as m from "@/paraglide/messages.js";
import { useFileExport } from "../hooks/use-file-export";

type Props = { capabilityToken: string; filename: string };

/** Closing or changing the source retires its attempt, even in the main header. */
export function SaveCopyControl(props: Props) {
  return <SourceSaveControl key={props.capabilityToken} {...props} />;
}

function SourceSaveControl({ capabilityToken, filename }: Props) {
  const copy = useFileExport(capabilityToken, filename);
  const label = copy.pending
    ? m.file_export_cancel()
    : m.file_export_save_copy();
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type="button"
          size="icon-sm"
          variant="ghost"
          aria-label={label}
          onClick={copy.pending ? copy.cancel : copy.save}
        >
          {copy.pending ? (
            <LoaderCircle className="animate-spin" />
          ) : (
            <Download />
          )}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}
