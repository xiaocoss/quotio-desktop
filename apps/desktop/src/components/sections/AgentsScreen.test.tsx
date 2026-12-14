import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { mockAppState } from "../../dev/mockBackend";
import { I18nProvider } from "../../i18n";
import { AgentsScreen } from "./AgentsScreen";

function renderWithoutInstalledAgents(hasProfile: boolean) {
  const appState = {
    ...mockAppState,
    agents: mockAppState.agents.map((agent) => ({ ...agent, installed: false, binary_path: null })),
    settings: {
      ...mockAppState.settings,
      codex_app_path: "",
      codex_profiles: hasProfile ? mockAppState.settings.codex_profiles : [],
    },
  };
  return renderToStaticMarkup(
    <I18nProvider locale="zh">
      <AgentsScreen
        appState={appState}
        isBusy={false}
        action={null}
        agentResult={null}
        agentBackups={{}}
        agentConfigurations={{}}
        availableModels={[]}
        onRefreshAgents={vi.fn()}
        onReadConfiguration={vi.fn()}
        onConfigureAgent={vi.fn()}
        onListBackups={vi.fn()}
        onRestoreBackup={vi.fn()}
        onResetConfiguration={vi.fn()}
        onSaveSettings={vi.fn()}
      />
    </I18nProvider>,
  );
}

describe("Codex launch profiles when detection fails", () => {
  it("keeps saved app and CLI profiles visible and editable", () => {
    const html = renderWithoutInstalledAgents(true);
    expect(html).toContain("暂未检测到 Codex");
    for (const profile of mockAppState.settings.codex_profiles) {
      expect(html).toContain(profile.name);
      expect(html).toContain(profile.model);
      expect(html).not.toContain(profile.api_key);
    }
    expect(html).toContain("编辑");
  });

  it("keeps the detection and creation controls available without profiles", () => {
    const html = renderWithoutInstalledAgents(false);
    expect(html).toContain('class="detect-link"');
    expect(html).toContain("新建方案");
    expect(html).not.toContain("scheme-card--idle");
  });
});
