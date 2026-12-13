/**
 * 退出登录：只清除本机 CodingHub 设备 Cookie（服务端清 `ch_pw_ok`/`ch_device`/`ch_ovis_device`），
 * 绝不吊销白名单设备——同一设备之后走标准两步登录即可重新进入。
 */
export async function codinghubSignOut(): Promise<void> {
  await fetch("/_portal/api/auth/logout", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: "{}",
  });
}
