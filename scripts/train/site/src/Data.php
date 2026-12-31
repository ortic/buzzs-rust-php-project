<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
declare(strict_types=1);

namespace Train;

use PDO;

/** Databases: SQLite through PDO always, MySQL through mysqli and PDO when there is one. */
final class Data
{
    public function __construct(private readonly Config $config)
    {
    }

    public function show(Request $request): Response
    {
        $result = ['sqlite' => $this->pdo(new PDO('sqlite::memory:'), true)];
        $my = $this->config['mysql'];
        if (count($my) === 4) {
            try {
                $result['mysqli'] = $this->mysqli($my);
                $result['mysql'] = $this->pdo(new PDO("mysql:host={$my['host']};dbname={$my['database']};charset=utf8mb4", $my['user'], $my['password']), false);
            } catch (\mysqli_sql_exception | \PDOException $e) {
                $result['failed'] = $e->getMessage();  // (serve.py says so, and the rest is trained.)
            }
        }
        return Response::json($result);
    }

    private function pdo(PDO $db, bool $sqlite): array
    {
        $db->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
        $db->setAttribute(PDO::ATTR_DEFAULT_FETCH_MODE, PDO::FETCH_ASSOC);
        $db->exec('CREATE TEMPORARY TABLE train_item (id INTEGER PRIMARY KEY ' . ($sqlite ? 'AUTOINCREMENT' : 'AUTO_INCREMENT') . ', name VARCHAR(80) NOT NULL, price DECIMAL(8,2), note TEXT NULL)');
        $db->beginTransaction();
        $insert = $db->prepare('INSERT INTO train_item (name, price, note) VALUES (:name, :price, :note)');
        for ($i = 1; $i <= 20; $i++) {
            $insert->bindValue(':name', "item $i");
            $insert->bindValue(':price', $i * 1.25);
            $insert->bindValue(':note', $i % 3 ? null : str_repeat('n', $i), $i % 3 ? PDO::PARAM_NULL : PDO::PARAM_STR);
            $insert->execute();
        }
        $db->commit();
        $out = ['last' => $db->lastInsertId(), 'count' => (int) $db->query('SELECT COUNT(*) FROM train_item')->fetchColumn()];
        $select = $db->prepare('SELECT id, name, price, note FROM train_item WHERE id > ? AND name LIKE ? ORDER BY price DESC LIMIT 8');
        foreach ([PDO::FETCH_ASSOC, PDO::FETCH_NUM, PDO::FETCH_BOTH, PDO::FETCH_OBJ, PDO::FETCH_KEY_PAIR => 'SELECT id, name FROM train_item WHERE id < 5', PDO::FETCH_COLUMN] as $mode => $sql) {
            if (is_string($sql)) {
                $out['pairs'] = $db->query($sql)->fetchAll($mode);
                continue;
            }
            $select->execute([5, 'item%']);
            $rows = $select->fetchAll($sql);
            $out[] = count($rows) . ':' . md5(serialize($rows));
        }
        $select->execute([1, '%2']);
        while ($row = $select->fetch()) {
            $out['rows'][$row['name']] = $row['note'] ?? 'none';
        }
        $select->setFetchMode(PDO::FETCH_CLASS, Item::class, ['made']);
        $select->execute([15, 'item%']);
        foreach ($select as $item) {
            $out['items'][] = $item->label();
        }
        $db->prepare('UPDATE train_item SET name = ? WHERE id = ?')->execute(['changed', 3]);
        $out['changed'] = $db->query('SELECT name FROM train_item WHERE id = 3')->fetch()['name'];
        try {
            $db->query('SELECT * FROM nothing_here');
        } catch (\PDOException $e) {
            $out['error'] = $e->getCode();
        }
        return $out;
    }

    private function mysqli(array $my): array
    {
        mysqli_report(MYSQLI_REPORT_ERROR | MYSQLI_REPORT_STRICT);
        $db = new \mysqli($my['host'], $my['user'], $my['password'], $my['database']);
        $db->set_charset('utf8mb4');
        $db->query('CREATE TEMPORARY TABLE train_note (id INT AUTO_INCREMENT PRIMARY KEY, title VARCHAR(80), body TEXT, stars DOUBLE, made DATETIME)');
        $values = [];
        for ($i = 1; $i <= 20; $i++) {
            $values[] = sprintf("('%s', '%s', %F, '%s')", $db->real_escape_string("It's $i"), $db->real_escape_string(str_repeat("line \"$i\"\n", $i)), $i / 3, date('Y-m-d H:i:s', 86400 * $i));
        }
        $db->query('INSERT INTO train_note (title, body, stars, made) VALUES ' . implode(', ', $values));
        $out = ['rows' => $db->affected_rows, 'id' => $db->insert_id];
        $result = $db->query('SELECT * FROM train_note ORDER BY stars DESC');
        while ($row = $result->fetch_assoc()) {
            $out['assoc'] = ($out['assoc'] ?? 0) + strlen($row['title']);
        }
        $result->data_seek(0);
        while ($row = $result->fetch_object()) {
            $out['object'] = $row->title;
        }
        $result->free();
        $out['all'] = count($db->query('SELECT id, title FROM train_note WHERE id < 6')->fetch_all(MYSQLI_ASSOC));
        [$out['one']] = $db->query('SELECT COUNT(*) FROM train_note')->fetch_row();
        $statement = $db->prepare('SELECT id, title, stars FROM train_note WHERE id > ? AND title LIKE ? ORDER BY id');
        $after = 12;
        $like = 'It%';
        $statement->bind_param('is', $after, $like);
        $statement->execute();
        $statement->bind_result($id, $title, $stars);
        while ($statement->fetch()) {
            $out['bound'][$id] = "$title $stars";
        }
        $statement->close();
        $rows = $db->execute_query('SELECT title FROM train_note WHERE id = ?', [3])->fetch_all();
        $out['fields'] = array_map(fn (object $f): string => $f->name, $db->query('SELECT id, body FROM train_note LIMIT 1')->fetch_fields());
        $db->close();
        return $out + ['third' => $rows[0][0]];
    }
}
