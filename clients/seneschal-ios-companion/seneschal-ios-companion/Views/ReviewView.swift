//
//  ReviewView.swift
//  seneschal-ios-companion
//
//  Memory provenance/revert and pending task approvals (issue #60).
//

import SwiftUI

@MainActor
final class ReviewViewModel: ObservableObject {
    @Published var memory: MemoryReviewResponse?
    @Published var tasks: TaskReviewResponse?
    @Published var loading = false
    @Published var busyId: String?
    @Published var error: String?

    private var client: ControlClient?

    func configure(client: ControlClient?) {
        self.client = client
    }

    func refresh() async {
        guard let client else {
            error = "Not connected to Control"
            return
        }
        loading = true
        error = nil
        defer { loading = false }
        do {
            async let memoryTask = client.getMemoryReview()
            async let taskTask = client.getTaskReview()
            let (memoryResult, taskResult) = try await (memoryTask, taskTask)
            memory = memoryResult
            tasks = taskResult
        } catch {
            self.error = error.localizedDescription
        }
    }

    func resolve(_ approval: ActionAuditEntry, allow: Bool) async {
        guard let client else { return }
        busyId = approval.id
        error = nil
        defer { busyId = nil }
        do {
            try await client.resolveApproval(id: approval.id, allow: allow)
            await refresh()
        } catch {
            self.error = error.localizedDescription
        }
    }

    func revert(_ action: ActionAuditEntry) async {
        guard let client else { return }
        busyId = action.id
        error = nil
        defer { busyId = nil }
        do {
            _ = try await client.revertAction(id: action.id)
            await refresh()
        } catch {
            self.error = error.localizedDescription
        }
    }
}

struct ReviewView: View {
    @EnvironmentObject var vm: CompanionViewModel
    @StateObject private var review = ReviewViewModel()

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let error = review.error {
                        Text(error)
                            .font(.caption)
                            .foregroundColor(.red)
                    }
                    if let tasks = review.tasks, !tasks.pendingApprovals.isEmpty {
                        sectionTitle("Pending approvals (\(tasks.pendingApprovals.count))")
                        ForEach(tasks.pendingApprovals) { approval in
                            approvalCard(approval)
                        }
                    }
                    if let memory = review.memory {
                        sectionTitle("Profile (\(memory.profile.count))")
                        ForEach(memory.profile) { entry in
                            card {
                                Text(entry.key).font(.headline)
                                Text(entry.value)
                                Text("Origin: \(entry.origin) · Confidence: \(Int(entry.confidence * 100))%")
                                    .font(.caption)
                                    .foregroundColor(.secondary)
                            }
                        }
                        sectionTitle("Rules (\(memory.rules.count))")
                        ForEach(memory.rules) { rule in
                            card {
                                Text(rule.topic).font(.headline)
                                Text(rule.text)
                                Text("Origin: \(rule.origin)")
                                    .font(.caption)
                                    .foregroundColor(.secondary)
                            }
                        }
                        sectionTitle("Memories (\(memory.memories.count))")
                        ForEach(memory.memories) { entry in
                            card {
                                Text("#\(entry.id) · \(entry.category)").font(.headline)
                                Text(entry.content)
                                Text("Origin: \(entry.origin) · Confidence: \(Int(entry.confidence * 100))%")
                                    .font(.caption)
                                    .foregroundColor(.secondary)
                            }
                        }
                        sectionTitle("Actions (\(memory.actions.count))")
                        ForEach(memory.actions) { action in
                            card {
                                Text(action.summary).font(.headline)
                                Text("\(action.actionClass) · \(action.status) · origin: \(action.origin)")
                                    .font(.caption)
                                    .foregroundColor(.secondary)
                                if action.undoAvailable && action.status == "applied" && action.revertedAt == nil {
                                    Button("Revert") {
                                        Task { await review.revert(action) }
                                    }
                                    .disabled(review.busyId == action.id)
                                }
                            }
                        }
                    }
                    if let tasks = review.tasks {
                        sectionTitle("Delegated tasks (\(tasks.tasks.count))")
                        ForEach(tasks.tasks) { task in
                            card {
                                Text(task.objectivePreview).font(.headline)
                                Text("\(task.kind) · \(task.status) · delivery: \(task.deliveryStatus)")
                                    .font(.caption)
                                    .foregroundColor(.secondary)
                                if let result = task.resultPreview, !result.isEmpty {
                                    Text(result).font(.caption)
                                }
                            }
                        }
                    }
                }
                .padding()
            }
            .navigationTitle("Review")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { vm.reviewSheetOpen = false }
                }
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await review.refresh() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .disabled(review.loading)
                }
            }
            .onAppear {
                review.configure(client: vm.sharedControlClient)
                Task { await review.refresh() }
            }
        }
    }

    private func sectionTitle(_ text: String) -> some View {
        Text(text)
            .font(.headline)
            .padding(.top, 8)
    }

    private func card<Content: View>(@ViewBuilder _ content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            content()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
        .background(Color(.secondarySystemBackground))
        .cornerRadius(10)
    }

    private func approvalCard(_ approval: ActionAuditEntry) -> some View {
        card {
            Text(approval.summary).font(.headline)
            Text("\(approval.tool) · \(approval.actionClass) · origin: \(approval.origin)")
                .font(.caption)
                .foregroundColor(.secondary)
            if approval.untrusted {
                Text("Derived from untrusted content; confirmation required.")
                    .font(.caption)
                    .foregroundColor(.orange)
            }
            HStack {
                Button("Approve") {
                    Task { await review.resolve(approval, allow: true) }
                }
                .buttonStyle(.borderedProminent)
                .disabled(review.busyId == approval.id)
                Button("Deny", role: .destructive) {
                    Task { await review.resolve(approval, allow: false) }
                }
                .disabled(review.busyId == approval.id)
            }
        }
    }
}
