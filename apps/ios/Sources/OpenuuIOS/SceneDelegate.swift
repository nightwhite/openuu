import UIKit

final class SceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?

    func scene(
        _ scene: UIScene,
        willConnectTo session: UISceneSession,
        options connectionOptions: UIScene.ConnectionOptions
    ) {
        guard let windowScene = scene as? UIWindowScene else { return }
        let window = UIWindow(windowScene: windowScene)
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
