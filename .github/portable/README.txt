haxsd byok 绿色免安装版（Windows x64）
=======================================

这是不需要安装器的便携版本：解压后直接运行 haxsd-byok-desktop.exe，
不会写安装注册表，也不需要管理员权限。

目录说明
--------
haxsd-byok-desktop.exe   主程序
WebView2Loader.dll       WebView2 加载器，必须和 exe 放在一起
portable.flag            便携模式标记，请不要删除
data\                    首次启动后自动创建，保存所有可写数据
LICENSE                  开源许可证
THIRD_PARTY_NOTICES.md   第三方声明

数据与卸载
----------
- 数据库、日志、插件运行时、CA 与 WebView2 缓存全部保存在本目录的 data\ 下。
- 删除整个文件夹即完成卸载，不会留下安装注册表项。
- 请不要把本目录解压到 Program Files 等需要管理员权限才能写入的位置。
- 如果曾手动安装过本机 CA 证书，需要在系统证书管理器中单独删除该证书；
  只删除本目录不会移除证书。

更新
----
绿色版支持应用内自更新：设置页的「软件更新」会检查官方 Releases 的签名更新包，
验证签名后自动替换主程序与 WebView2Loader.dll 并重启，保留本目录的 data\ 与
portable.flag。
也可以手动更新：
1. 退出 haxsd byok；
2. 下载新版 *-portable.zip 并解压；
3. 保留原来的 data\ 文件夹，用新目录中的 exe、dll 和 portable.flag 覆盖旧文件
   （或直接把旧 data\ 移到新解压目录）；
4. 重新运行 exe。

系统要求
--------
Windows 10/11 x64，需要 WebView2 Runtime（Windows 11 通常已自带）。
