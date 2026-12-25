import UIKit

final class SceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?
    private weak var pair: WindowPairController?

    func sceneWillResignActive(_ scene: UIScene) {
        pair?.clearFocus(in: scene)
        (window?.rootViewController as? MainViewController)?.resignRemoteInput(in: scene)
    }

    func sceneDidDisconnect(_ scene: UIScene) {
        if let pair, let scene = scene as? UIWindowScene {
            window?.rootViewController = nil
            pair.rejoin(scene)
            self.pair = nil
        } else {
            (window?.rootViewController as? MainViewController)?.endRemoteSession()
        }
    }

    func scene(
        _ scene: UIScene,
        willConnectTo session: UISceneSession,
        options connectionOptions: UIScene.ConnectionOptions
    ) {
        guard let windowScene = scene as? UIWindowScene else { return }
        let window = UIWindow(windowScene: windowScene)
        if let activity = connectionOptions.userActivities.first(where: { $0.activityType == WindowPairController.activityType }) {
            for case let source as UIWindowScene in UIApplication.shared.connectedScenes {
                guard let owner = (source.delegate as? SceneDelegate)?.window?.rootViewController?.presentedViewController as? WindowPairController,
                      let pane = owner.moveSecond(to: windowScene, activity: activity) else { continue }
                pair = owner
                window.rootViewController = pane
                window.makeKeyAndVisible()
                self.window = window
                return
            }
            // The originating session ended before iPadOS delivered the activity.
            UIApplication.shared.requestSceneSessionDestruction(session, options: nil)
            return
        }
        let root = MainViewController()
        window.rootViewController = root
        window.makeKeyAndVisible()
        self.window = window

        for ctx in connectionOptions.urlContexts {
            root.open(ctx.url)
        }
    }

    func scene(_ scene: UIScene, openURLContexts URLContexts: Set<UIOpenURLContext>) {
        guard let root = window?.rootViewController as? MainViewController else { return }
        for ctx in URLContexts {
            root.open(ctx.url)
        }
    }
}
