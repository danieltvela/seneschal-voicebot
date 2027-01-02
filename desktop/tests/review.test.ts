import { describe, expect, it } from "vitest";
import {
  actionClassLabel,
  actionNeedsApproval,
  actionStatusLabel,
  canRevertAction,
  confidenceLabel,
  originLabel,
  taskStatusLabel,
  type ActionAuditRecord,
} from "../src/lib/review";

function action(overrides: Partial<ActionAuditRecord> = {}): ActionAuditRecord {
  return {
    id: "act_1",
    created_at: "2027-01-02T00:00:00Z",
    tool: "personal_context",
    action: "profile",
    action_class: "reversible_write",
    summary: "personal_context profile city = Madrid",
    origin: "user",
    untrusted: false,
    task_id: null,
    delegation_id: null,
    status: "applied",
    approval_required: true,
    decision: "allow",
    denial_reason: null,
    result_summary: "Perfil actualizado",
    reverted_at: null,
    undo_available: true,
    ...overrides,
  };
}

describe("review presentation helpers", () => {
  it("labels origins including untrusted sources", () => {
    expect(originLabel("user")).toBe("User");
    expect(originLabel("web")).toBe("Web (untrusted)");
    expect(originLabel("file")).toBe("File (untrusted)");
    expect(originLabel("buzz")).toBe("Buzz (untrusted)");
    expect(originLabel("custom")).toBe("custom");
  });

  it("formats confidence and action metadata", () => {
    expect(confidenceLabel(0.9)).toBe("90%");
    expect(confidenceLabel(Number.NaN)).toBe("—");
    expect(actionClassLabel("external_communication")).toBe(
      "External communication",
    );
    expect(actionStatusLabel("pending")).toBe("Pending approval");
    expect(taskStatusLabel("running")).toBe("Running");
  });

  it("detects pending approvals and revertible actions", () => {
    expect(actionNeedsApproval(action({ status: "pending" }))).toBe(true);
    expect(actionNeedsApproval(action())).toBe(false);
    expect(canRevertAction(action())).toBe(true);
    expect(canRevertAction(action({ reverted_at: "2027-01-02T00:01:00Z" }))).toBe(
      false,
    );
    expect(canRevertAction(action({ undo_available: false }))).toBe(false);
    expect(canRevertAction(action({ status: "failed" }))).toBe(false);
  });
});
