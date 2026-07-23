import {
  Alert,
  Button,
  Code,
  Group,
  Modal,
  Select,
  Stack,
  Text,
  TextInput,
} from "@mantine/core";
import { notifications } from "@mantine/notifications";
import {
  IconBrandGit,
  IconBrandThingiverse,
  IconKey,
  IconLink,
  IconWorldDownload,
} from "@tabler/icons-react";
import { useEffect, useMemo, useState } from "react";
import type { Folder } from "../lib/types";
import { api } from "../lib/api";
import { ensureCoverFromStl } from "../lib/cover";

interface Props {
  opened: boolean;
  onClose: () => void;
  folders: Folder[];
  defaultFolderId: number | null;
  onCreated: () => void;
}

const PLACEHOLDER = "https://www.thingiverse.com/thing:763622  ·  https://github.com/owner/repo";

type SourceKind = "thingiverse" | "git" | "myminifactory" | "empty" | "unknown";

// Mirrors the backend dispatch just enough to show the right hint as the user types.
function detectSource(raw: string): SourceKind {
  const url = raw.trim();
  if (!url) return "empty";
  if (/thing:\d+/.test(url) || /\/things\/\d+/.test(url)) return "thingiverse";
  let host = "";
  try {
    host = new URL(url).host.toLowerCase().replace(/^www\./, "");
  } catch {
    /* not a full URL */
  }
  if (host === "myminifactory.com") return "myminifactory";
  if (host === "github.com" || host === "gitlab.com" || host === "codeberg.org") return "git";
  if (/\.git\/?$/.test(url)) return "git";
  return "unknown";
}

export function ImportFromUrlDialog({
  opened,
  onClose,
  folders,
  defaultFolderId,
  onCreated,
}: Props) {
  const [url, setUrl] = useState("");
  const [folderId, setFolderId] = useState<string | null>(
    defaultFolderId != null ? String(defaultFolderId) : null,
  );
  const [submitting, setSubmitting] = useState(false);
  const [hasToken, setHasToken] = useState<boolean | null>(null);

  useEffect(() => {
    if (!opened) return;
    setFolderId(defaultFolderId != null ? String(defaultFolderId) : null);
    setUrl("");
    api
      .getThingiverseToken()
      .then((t) => setHasToken(!!t))
      .catch(() => setHasToken(false));
  }, [opened, defaultFolderId]);

  const kind = useMemo(() => detectSource(url), [url]);

  const submit = async () => {
    const trimmed = url.trim();
    if (!trimmed) return;
    setSubmitting(true);
    try {
      const report = await api.importFromUrl(trimmed, folderId ? Number(folderId) : null);
      const parts: string[] = [];
      if (report.model_files_imported > 0) {
        parts.push(
          `${report.model_files_imported} model file${report.model_files_imported === 1 ? "" : "s"}`,
        );
      }
      if (report.cover_imported) parts.push("cover image");
      if (report.files_skipped > 0) parts.push(`${report.files_skipped} skipped`);
      const summary = parts.length > 0 ? parts.join(", ") : "metadata only";

      // No cover image came with the import → snapshot the first STL part.
      if (!report.cover_imported) await ensureCoverFromStl(report.object.id);

      notifications.show({
        color: report.auth_required ? "yellow" : "green",
        title: report.auth_required ? "Imported metadata only" : `Imported "${report.object.name}"`,
        message: report.warning ?? summary,
      });
      onCreated();
      onClose();
    } catch (e) {
      notifications.show({ color: "red", title: "Import failed", message: String(e) });
    } finally {
      setSubmitting(false);
    }
  };

  const leftIcon =
    kind === "git" ? (
      <IconBrandGit size={16} />
    ) : kind === "thingiverse" ? (
      <IconBrandThingiverse size={16} />
    ) : (
      <IconLink size={16} />
    );

  return (
    <Modal
      opened={opened}
      onClose={onClose}
      title={
        <Group gap="xs">
          <IconWorldDownload size={18} />
          <Text fw={600}>Import from URL</Text>
        </Group>
      }
      size="lg"
      centered
    >
      <Stack>
        <Text size="sm" c="dimmed">
          Paste a link and we'll figure out the source. Supported: Thingiverse{" "}
          <Code>thing:NNN</Code> pages, GitHub / GitLab / Codeberg repositories (or a{" "}
          <Code>/tree/&lt;branch&gt;/&lt;folder&gt;</Code> subfolder), any other{" "}
          <Code>.git</Code> URL, and MyMiniFactory objects.
        </Text>

        <TextInput
          label="URL"
          placeholder={PLACEHOLDER}
          value={url}
          onChange={(e) => setUrl(e.currentTarget.value)}
          autoFocus
          leftSection={leftIcon}
        />

        <Select
          label="Destination folder"
          placeholder="(root)"
          data={[
            { value: "", label: "(root)" },
            ...folders.map((f) => ({ value: String(f.id), label: f.name })),
          ]}
          value={folderId ?? ""}
          onChange={(v) => setFolderId(v && v.length > 0 ? v : null)}
          clearable
        />

        {kind === "git" && (
          <Alert color="blue" icon={<IconBrandGit size={16} />} title="Git repository">
            The repository (or the linked subfolder) will be downloaded and every model, gcode,
            and image file inside it imported. Add a token in{" "}
            <Text span fw={600}>Settings → Git hosts</Text> for private repos.
          </Alert>
        )}

        {kind === "myminifactory" && (
          <Alert color="blue" icon={<IconKey size={16} />} title="MyMiniFactory">
            Imports title, author, license, and cover image. File downloads need an OAuth login
            (not yet supported), so no STL files are fetched. Requires an API key in{" "}
            <Text span fw={600}>Settings → MyMiniFactory</Text>.
          </Alert>
        )}

        {kind === "thingiverse" && hasToken === false && (
          <Alert color="yellow" icon={<IconKey size={16} />} title="No Thingiverse API token">
            Without a token, only the page metadata and cover image are imported — no STL/3MF
            files. Add a token in <Text span fw={600}>Settings → Thingiverse</Text> to enable
            full file downloads.
          </Alert>
        )}

        <Group justify="flex-end">
          <Button variant="subtle" onClick={onClose}>
            Cancel
          </Button>
          <Button onClick={submit} loading={submitting} disabled={!url.trim()}>
            Import
          </Button>
        </Group>
      </Stack>
    </Modal>
  );
}
