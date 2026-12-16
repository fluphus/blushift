import { isAbsoluteMediaPath, newOutputPath } from "./mediaPaths.ts";

for (const [parent, expected] of [
  ["D:\\", "D:\\Disc-123"],
  ["D:\\Backup\\", "D:\\Backup\\Disc-123"],
  ["\\\\nas\\Video", "\\\\nas\\Video\\Disc-123"],
  ["/", "/Disc-123"],
  ["/media/Movies/", "/media/Movies/Disc-123"],
]) {
  const path = newOutputPath(parent, "Disc", 123);
  if (path !== expected || !isAbsoluteMediaPath(path)) throw Error("备份位置错误 " + path);
}
for (const path of ["", "D:Video", "Video", "../movie", "\\\\nas", "/backup\0name"]) {
  if (isAbsoluteMediaPath(path)) throw Error("误接受路径 " + path);
}
