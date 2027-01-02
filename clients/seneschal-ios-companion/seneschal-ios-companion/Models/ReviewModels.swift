//
//  ReviewModels.swift
//  seneschal-ios-companion
//
//  Codable mirror of the Control review routes (issue #60): memory provenance,
//  action audit/revert and durable task approvals.
//

import Foundation

struct ProfileReviewEntry: Codable, Identifiable, Equatable, Sendable {
    let key: String
    let value: String
    let confidence: Double
    let origin: String

    var id: String { key }
}

struct RuleReviewEntry: Codable, Identifiable, Equatable, Sendable {
    let topic: String
    let text: String
    let origin: String

    var id: String { topic }
}

struct MemoryReviewEntry: Codable, Identifiable, Equatable, Sendable {
    let id: Int
    let category: String
    let content: String
    let origin: String
    let confidence: Double
}

struct ActionAuditEntry: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let createdAt: String
    let tool: String
    let action: String
    let actionClass: String
    let summary: String
    let origin: String
    let untrusted: Bool
    let taskId: String?
    let delegationId: String?
    let status: String
    let approvalRequired: Bool
    let decision: String?
    let denialReason: String?
    let resultSummary: String?
    let revertedAt: String?
    let undoAvailable: Bool

    enum CodingKeys: String, CodingKey {
        case id
        case createdAt = "created_at"
        case tool
        case action
        case actionClass = "action_class"
        case summary
        case origin
        case untrusted
        case taskId = "task_id"
        case delegationId = "delegation_id"
        case status
        case approvalRequired = "approval_required"
        case decision
        case denialReason = "denial_reason"
        case resultSummary = "result_summary"
        case revertedAt = "reverted_at"
        case undoAvailable = "undo_available"
    }
}

struct MemoryReviewResponse: Codable, Equatable, Sendable {
    let profile: [ProfileReviewEntry]
    let rules: [RuleReviewEntry]
    let memories: [MemoryReviewEntry]
    let actions: [ActionAuditEntry]
}

struct TaskReviewEntry: Codable, Identifiable, Equatable, Sendable {
    let delegationId: String
    let backend: String
    let kind: String
    let executionKind: String
    let status: String
    let deliveryStatus: String
    let objective: String
    let objectivePreview: String
    let resultPreview: String?
    let lastError: String?
    let createdAt: String
    let updatedAt: String
    let pendingApprovals: [ActionAuditEntry]

    var id: String { delegationId }

    enum CodingKeys: String, CodingKey {
        case delegationId = "delegation_id"
        case backend
        case kind
        case executionKind = "execution_kind"
        case status
        case deliveryStatus = "delivery_status"
        case objective
        case objectivePreview = "objective_preview"
        case resultPreview = "result_preview"
        case lastError = "last_error"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
        case pendingApprovals = "pending_approvals"
    }
}

struct TaskReviewResponse: Codable, Equatable, Sendable {
    let tasks: [TaskReviewEntry]
    let pendingApprovals: [ActionAuditEntry]

    enum CodingKeys: String, CodingKey {
        case tasks
        case pendingApprovals = "pending_approvals"
    }
}
