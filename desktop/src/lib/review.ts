import { invoke } from "@tauri-apps/api/core";

export interface ProfileRecord {
  key: string;
  value: string;
  confidence: number;
  origin: string;
}

export interface RuleRecord {
  topic: string;
  text: string;
  origin: string;
}

export interface MemoryRecord {
  id: number;
  category: string;
  content: string;
  origin: string;
  confidence: number;
}

export interface ActionAuditRecord {
  id: string;
  created_at: string;
  tool: string;
  action: string;
  action_class: string;
  summary: string;
  origin: string;
  untrusted: boolean;
  task_id: string | null;
  delegation_id: string | null;
  status: string;
  approval_required: boolean;
  decision: string | null;
  denial_reason: string | null;
  result_summary: string | null;
  reverted_at: string | null;
  undo_available: boolean;
}

export interface MemoryReview {
  profile: ProfileRecord[];
  rules: RuleRecord[];
  memories: MemoryRecord[];
  actions: ActionAuditRecord[];
}

export interface DelegationRecord {
  delegation_id: string;
  backend: string;
  kind: string;
  execution_kind: string;
  status: string;
  delivery_status: string;
  objective: string;
  objective_preview: string;
  result_preview: string | null;
  last_error: string | null;
  created_at: string;
  updated_at: string;
  pending_approvals: ActionAuditRecord[];
}

export interface TaskReview {
  tasks: DelegationRecord[];
  pending_approvals: (ActionAuditRecord & {
    task_objective?: string;
    task_status?: string;
    task_kind?: string;
  })[];
}

export async function loadMemoryReview(): Promise<MemoryReview> {
  return invoke<MemoryReview>("get_memory_review");
}

export async function loadTaskReview(): Promise<TaskReview> {
  return invoke<TaskReview>("get_tasks_review");
}

export async function revertMemoryAction(id: string): Promise<ActionAuditRecord> {
  return invoke<ActionAuditRecord>("revert_memory_action", { id });
}

export async function resolveTaskApproval(id: string, allow: boolean): Promise<void> {
  await invoke("resolve_task_approval", { id, allow });
}

export function originLabel(origin: string): string {
  const labels: Record<string, string> = {
    user: "User",
    web: "Web (untrusted)",
    file: "File (untrusted)",
    buzz: "Buzz (untrusted)",
    migration: "Migration",
    unknown: "Unknown",
  };
  return labels[origin] ?? origin;
}

export function confidenceLabel(confidence: number): string {
  if (!Number.isFinite(confidence)) return "—";
  return `${Math.round(confidence * 100)}%`;
}

export function actionStatusLabel(status: string): string {
  const labels: Record<string, string> = {
    allowed: "Allowed (read)",
    pending: "Pending approval",
    approved: "Approved",
    applied: "Applied",
    denied: "Denied",
    failed: "Failed",
    reverted: "Reverted",
  };
  return labels[status] ?? status;
}

export function actionClassLabel(actionClass: string): string {
  const labels: Record<string, string> = {
    read: "Read",
    reversible_write: "Reversible write",
    external_communication: "External communication",
    destructive: "Destructive",
  };
  return labels[actionClass] ?? actionClass;
}

export function taskStatusLabel(status: string): string {
  const labels: Record<string, string> = {
    running: "Running",
    recovering: "Recovering",
    completed_pending_delivery: "Completed (pending delivery)",
    delivered: "Delivered",
    interrupted: "Interrupted",
    failed: "Failed",
    cancelled: "Cancelled",
  };
  return labels[status] ?? status;
}

export function actionNeedsApproval(action: ActionAuditRecord): boolean {
  return action.status === "pending";
}

export function canRevertAction(action: ActionAuditRecord): boolean {
  return action.undo_available && action.status === "applied" && !action.reverted_at;
}
