<?php // glob:// iterators: the path is the folder found, not the pattern
$d = sys_get_temp_dir() . '/globsteps' . getmypid(); mkdir($d); mkdir("$d/sub.zz"); chdir($d); foreach (['a.zz', 'b.zz', 'sub.zz/c.zz'] as $f) file_put_contents($f, $f);
$say = fn($v) => is_string($v) ? str_replace($d, 'D', $v) : json_encode($v);
foreach (['*.zz', './*.zz', "$d/*.zz", 'sub.zz/*.zz', 'glob://*.zz', "glob://$d/sub.zz/*", 'none*', 'sub.zz', '*/*.zz', '{a,b}.zz'] as $p)
    foreach (['GlobIterator', 'DirectoryIterator', 'FilesystemIterator', 'RecursiveDirectoryIterator'] as $c) {
        if ($c !== 'GlobIterator' && !str_starts_with($p, 'glob://')) $q = "glob://$p"; else $q = $p;
        echo "$c ", $say($q), "\n";
        try {
            $it = new $c($q); $l = [];
            foreach ($it as $k => $f) {
                $o = is_object($f) ? $f : new SplFileInfo($f);
                $r = []; foreach (['getPath', 'getFilename', 'getBasename', 'getPathname', 'isDir', 'isFile', 'getSize'] as $m) { try { $x = $o->$m(); if ($m === 'getSize' && $o->isDir()) $x = 0; } catch (Exception $e) { $x = get_class($e) . $e->getMessage(); } $r[] = $say($x); }
                $l[] = $say($k) . ': ' . implode(' | ', $r) . ' | ' . $say((string) $o) . ' | ' . $say((string) $o->getFileInfo()) . ' | ' . $say($o->getPathInfo() ? $o->getPathInfo()->getPathname() : null);
            }
            sort($l); echo implode("\n", $l), "\n", $say($it->getPath()), ' ', $say($it->getPathname()), "\n";
            if ($it instanceof RecursiveDirectoryIterator) { $n = 0; foreach (new RecursiveIteratorIterator($it) as $x) $n++; echo $n, ' ', $say($it->getSubPath()), "\n"; }
            if ($it instanceof GlobIterator) echo count($it), "\n";
        } catch (Throwable $e) { echo get_class($e), ' ', $say($e->getMessage()), "\n"; }
    }
foreach (['sub.zz/c.zz', 'a.zz', 'b.zz'] as $f) unlink($f); rmdir('sub.zz'); chdir('/'); rmdir($d);
