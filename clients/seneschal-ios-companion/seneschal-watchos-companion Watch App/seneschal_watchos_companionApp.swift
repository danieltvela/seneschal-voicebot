//
//  seneschal_watchos_companionApp.swift
//  seneschal-watchos-companion Watch App
//

import SwiftUI

@main
struct seneschal_watchos_companionApp: App {
    @StateObject private var viewModel = WatchViewModel()
    
    var body: some Scene {
        WindowGroup {
            ContentView(viewModel: viewModel)
        }
    }
}
