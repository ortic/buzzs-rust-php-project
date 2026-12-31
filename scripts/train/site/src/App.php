<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
declare(strict_types=1);

namespace Train;

use Throwable;

final class App
{
    private Container $container;
    private Router $router;

    public function __construct(private array $config)
    {
        $this->container = new Container();
        $this->container->set(self::class, $this);
        $this->container->set(Config::class, new Config($config));
        $this->container->set(Events::class, static fn (): Events => new Events());
        $this->container->set(View::class, fn (Container $c): View => new View($config['paths']['templates'], $c->get(Translator::class), $c->get(Events::class)));
        $this->container->set(Translator::class, fn (): Translator => new Translator($config['paths']['lang'], $config['locale']));
        $this->router = new Router($this->container);
        $this->routes($this->router);
        $this->listeners($this->container->get(Events::class));
    }

    private function routes(Router $router): void
    {
        $router->get('/', [Pages::class, 'home'])->name('home');
        $router->get('/articles', [Pages::class, 'articles'])->name('articles')->with('session');
        $router->get('/articles/{slug:[a-z0-9-]+}', [Pages::class, 'article'])->name('article')->with('session');
        $router->map(['GET', 'POST'], '/contact', [Pages::class, 'contact'])->with('session', 'token');
        $router->get('/report', 'Train\Reports::show');
        $router->get('/api/{type}/{id:\d+}', fn (Request $request, string $type, string $id): Response => Response::json(['type' => $type, 'id' => (int) $id, 'agent' => $request->header('User-Agent')]));
        $router->map(['GET', 'POST'], '/api/{type}', new Api());
        $router->get('/data', [Data::class, 'show']);
        $router->get('/text', [Texts::class, 'show']);
        $router->get('/files', [Files::class, 'show']);
        $router->get('/language', [Language::class, 'show']);
        $router->get('/calls', 'calls_page');
        $router->get('/operands', 'operands_page');
        $router->get('/old/{rest:.*}', static fn (Request $request, string $rest): Response => Response::redirect('/' . $rest, 301));
        $router->middleware('session', static function (Request $request, callable $next): Response {
            $request->session = Session::start();
            $response = $next($request);
            $request->session->close();
            return $response;
        });
        $router->middleware('token', [Token::class, 'check']);
    }

    private function listeners(Events $events): void
    {
        $events->listen('title', 'trim');
        $events->listen('title', 'ucfirst', 5);
        $events->listen('title', fn (string $title): string => $title . ' - ' . $this->config['name'], 20);
        $events->listen('body', [Formatter::class, 'links'], 12);
        $events->listen('body', Formatter::class . '::quotes');
        $events->listen('body', [new Formatter(['wrap' => true]), 'paragraphs'], 8);
        $events->listen('sent', $this->sent(...));
    }

    private function sent(Response $response): void
    {
        $response->header('X-Time', sprintf('%.3f', (hrtime(true) - TRAIN_START) / 1e6));
        $response->header('X-Memory', human_size(memory_get_peak_usage()));
    }

    public function run(Request $request): Response
    {
        $level = ob_get_level();
        try {
            $response = $this->router->dispatch($request);
        } catch (NotFound $e) {
            $response = new Response($this->container->get(View::class)->render('error', ['message' => $e->getMessage(), 'code' => $e->getCode()]), 404);
        } catch (Throwable $e) {
            while (ob_get_level() > $level) {
                ob_end_clean();
            }
            error_log(get_class($e) . ': ' . $e->getMessage() . ' at ' . $e->getFile() . ':' . $e->getLine());
            $response = new Response($this->config['debug'] ? (string) $e : 'Error', 500);
        } finally {
            $this->container->get(Events::class)->fire('done', $request);
        }
        $this->container->get(Events::class)->fire('sent', $response);
        return $response;
    }
}
