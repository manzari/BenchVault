import {
  ActionIcon,
  Alert,
  Badge,
  Button,
  Code,
  Group,
  NumberInput,
  Paper,
  PasswordInput,
  SegmentedControl,
  Stack,
  Switch,
  Text,
  Title,
  Tooltip,
} from "@mantine/core";
import { notifications } from "@mantine/notifications";
import {
  IconAlertTriangle,
  IconCheck,
  IconCopy,
  IconRefresh,
  IconRobot,
} from "@tabler/icons-react";
import { ask } from "@tauri-apps/plugin-dialog";
import { useEffect, useState } from "react";
import { api } from "../lib/api";
import { notifyError, withErrorToast } from "../lib/errors";
import type { McpAccess, McpStatus } from "../lib/types";

const PORT_MIN = 1024;
const PORT_MAX = 65535;
const TOKEN_MASK = "••••••••••••••••";

type Pending = "enabled" | "access" | "port" | "token";

function claudeCommand(url: string, token: string) {
  return `claude mcp add --transport http benchvault ${url} --header "Authorization: Bearer ${token}"`;
}

function stdioConfig(command: string) {
  return `{
  "mcpServers": {
    "benchvault": {
      "command": ${JSON.stringify(command)},
      "args": ["mcp"]
    }
  }
}`;
}

function CopyAction({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(value);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch (e) {
      notifyError("Copy failed", e);
    }
  };

  return (
    <Tooltip label={copied ? "Copied" : label} withArrow>
      <ActionIcon
        variant="default"
        size="input-sm"
        color={copied ? "teal" : undefined}
        onClick={copy}
        aria-label={label}
      >
        {copied ? <IconCheck size={16} /> : <IconCopy size={16} />}
      </ActionIcon>
    </Tooltip>
  );
}

export function McpAccessCard() {
  const [status, setStatus] = useState<McpStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [pending, setPending] = useState<Pending | null>(null);
  const [port, setPort] = useState<number | string>("");
  const [revealed, setRevealed] = useState(false);

  useEffect(() => {
    api
      .getMcpStatus()
      .then((s) => {
        setStatus(s);
        setPort(s.port);
      })
      .catch((e) => notifyError("Could not load AI access settings", e))
      .finally(() => setLoading(false));
  }, []);

  const mutate = async (key: Pending, title: string, fn: () => Promise<McpStatus>) => {
    setPending(key);
    try {
      const r = await withErrorToast(title, fn);
      if (r.ok) setStatus(r.value);
      return r;
    } finally {
      setPending(null);
    }
  };

  const disabled = loading || !status || pending !== null;

  const parsedPort = typeof port === "number" ? port : Number.parseInt(port, 10);
  const portValid = Number.isInteger(parsedPort) && parsedPort >= PORT_MIN && parsedPort <= PORT_MAX;
  const portDirty = status != null && portValid && parsedPort !== status.port;

  const toggleEnabled = (next: boolean) =>
    mutate("enabled", next ? "Could not enable MCP server" : "Could not disable MCP server", () =>
      api.setMcpEnabled(next),
    );

  const changeAccess = (next: string) => {
    if (!status || next === status.access) return;
    mutate("access", "Could not change access level", () => api.setMcpAccess(next as McpAccess));
  };

  const savePort = async () => {
    if (!status || !portDirty || pending !== null) return;
    const r = await mutate("port", "Could not change port", () => api.setMcpPort(parsedPort));
    setPort(r.ok ? r.value.port : status.port);
    if (r.ok) {
      notifications.show({ color: "green", title: "MCP port saved", message: String(r.value.port) });
    }
  };

  const regenerate = async () => {
    const confirmed = await ask(
      "Regenerate the access token? The current token stops working immediately, so connected AI clients must be set up again with the new one.",
      { title: "Regenerate MCP token", kind: "warning" },
    );
    if (!confirmed) return;
    const r = await mutate("token", "Could not regenerate token", () => api.regenerateMcpToken());
    if (r.ok) {
      notifications.show({
        color: "green",
        title: "Token regenerated",
        message: "Update your AI clients with the new token.",
      });
    }
  };

  const badge =
    loading
      ? { color: "gray", text: "…" }
      : !status
        ? { color: "red", text: "unavailable" }
        : !status.enabled
          ? { color: "gray", text: "stopped" }
          : status.running
            ? { color: "green", text: `running on 127.0.0.1:${status.port}` }
            : status.error
              ? { color: "red", text: "failed to start" }
              : { color: "yellow", text: "not running" };

  return (
    <Paper withBorder p="md">
      <Stack gap="md">
        <Group gap="sm" align="center">
          <IconRobot size={20} />
          <Title order={4} m={0}>
            AI access (MCP)
          </Title>
        </Group>

        <Text size="sm" c="dimmed">
          Lets AI assistants such as Claude read — and optionally modify — your library through a
          local MCP server. The server only runs while BenchVault is open. Folders and objects marked
          &ldquo;Hide from AI&rdquo; are never exposed.
        </Text>

        <Group gap="sm" align="center">
          <Switch
            label="Enable MCP server"
            checked={status?.enabled ?? false}
            disabled={disabled}
            onChange={(e) => toggleEnabled(e.currentTarget.checked)}
          />
          <Badge color={badge.color} variant="light">
            {badge.text}
          </Badge>
        </Group>

        {status?.error && (
          <Alert color="red" icon={<IconAlertTriangle size={16} />} title="Server failed to start">
            {status.error}
          </Alert>
        )}

        {!loading && !status && (
          <Text size="sm" c="red">
            Could not load the MCP server settings.
          </Text>
        )}

        <Stack gap={4}>
          <Text size="sm" fw={500}>
            Access level
          </Text>
          <SegmentedControl
            style={{ alignSelf: "flex-start" }}
            value={status?.access ?? "read"}
            onChange={changeAccess}
            disabled={disabled}
            data={[
              { label: "Read-only", value: "read" },
              { label: "Read & write", value: "write" },
            ]}
          />
        </Stack>

        {status?.access === "write" && (
          <Alert color="yellow" icon={<IconAlertTriangle size={16} />} title="Write access">
            The AI can create, rename and move folders and objects, edit notes and tags, add files
            and import from URLs. It can never delete anything, and never sees or changes hidden
            items.
          </Alert>
        )}

        <Group align="flex-end" gap="sm">
          <NumberInput
            label="Port"
            description="Changing it restarts the server; reconnect your clients afterwards."
            value={port}
            onChange={setPort}
            onKeyDown={(e) => {
              if (e.key === "Enter") savePort();
            }}
            min={PORT_MIN}
            max={PORT_MAX}
            allowDecimal={false}
            allowNegative={false}
            clampBehavior="none"
            error={status && !portValid ? `Use a port from ${PORT_MIN} to ${PORT_MAX}` : undefined}
            disabled={disabled}
            style={{ width: 200 }}
          />
          <Button
            onClick={savePort}
            loading={pending === "port"}
            disabled={!portDirty || (disabled && pending !== "port")}
          >
            Save
          </Button>
        </Group>

        {status &&
          (status.token ? (
            <Group gap="xs" align="flex-end" wrap="nowrap">
              <PasswordInput
                style={{ flex: 1 }}
                label="Access token"
                value={status.token}
                readOnly
                visible={revealed}
                onVisibilityChange={setRevealed}
                styles={{ innerInput: { fontFamily: "var(--mantine-font-family-monospace)" } }}
              />
              <CopyAction value={status.token} label="Copy token" />
              <Button
                variant="light"
                color="red"
                leftSection={<IconRefresh size={16} />}
                onClick={regenerate}
                loading={pending === "token"}
                disabled={disabled && pending !== "token"}
              >
                Regenerate
              </Button>
            </Group>
          ) : (
            <Text size="sm" c="dimmed">
              An access token is created the first time you enable the server.
            </Text>
          ))}

        {status && (
          <Stack gap="xs">
            <Text size="sm" fw={500}>
              Connect Claude Code
            </Text>
            <Group gap="xs" align="center" wrap="nowrap">
              <Text size="sm" c="dimmed">
                Server URL
              </Text>
              <Code>{status.url}</Code>
              <CopyAction value={status.url} label="Copy URL" />
            </Group>
            {status.token && (
              <>
                <Text size="sm" c="dimmed">
                  Run this once in a terminal to add BenchVault to Claude Code (the copied command
                  includes the token):
                </Text>
                <Group gap="xs" align="flex-start" wrap="nowrap">
                  <Code
                    block
                    style={{ flex: 1, minWidth: 0, whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}
                  >
                    {claudeCommand(status.url, revealed ? status.token : TOKEN_MASK)}
                  </Code>
                  <CopyAction value={claudeCommand(status.url, status.token)} label="Copy command" />
                </Group>
              </>
            )}
          </Stack>
        )}

        {status?.stdio_command && (
          <Stack gap="xs">
            <Text size="sm" fw={500}>
              Connect Claude Desktop
            </Text>
            <Text size="sm" c="dimmed">
              For clients that start a local server, such as Claude Desktop, add this to the
              client&rsquo;s MCP config (<Code>claude_desktop_config.json</Code> for Claude Desktop).
              It holds no token; the command reads it from BenchVault&rsquo;s settings. BenchVault
              must be open with the server enabled.
            </Text>
            <Group gap="xs" align="flex-start" wrap="nowrap">
              <Code block style={{ flex: 1, minWidth: 0, overflowWrap: "anywhere" }}>
                {stdioConfig(status.stdio_command)}
              </Code>
              <CopyAction value={stdioConfig(status.stdio_command)} label="Copy config" />
            </Group>
          </Stack>
        )}

        <Text size="xs" c="dimmed">
          Known limitation: hiding only controls what this server returns. Files in the library
          folder on disk are not encrypted, so an assistant with direct filesystem access could
          still read them.
        </Text>
      </Stack>
    </Paper>
  );
}
