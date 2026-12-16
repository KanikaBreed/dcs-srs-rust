// Non-wire shims for the stock-client interop probe. The upstream packet,
// model, serializer and client-networking sources are linked unchanged
// (see StockClientProbe.csproj). These replace only logging, the Caliburn
// event-aggregator plumbing behind upstream's EventBus, the idle-timeout
// client-settings store, and updater version plumbing. No packet bytes,
// JSON shapes, enums, or handler behaviour are reimplemented here.
using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Threading;
using System.Threading.Tasks;

namespace NLog
{
    public class Logger
    {
        private void Log(string level, string message, Exception error)
        {
            Console.Error.WriteLine($"[{level}] {message}{(error == null ? "" : $" ({error.GetType().Name}: {error.Message})")}");
        }

        public void Trace(string message) => Log("TRACE", message, null);
        public void Debug(string message) => Log("DEBUG", message, null);
        public void Info(string message) => Log("INFO", message, null);
        public void Warn(string message) => Log("WARN", message, null);
        public void Warn(Exception error, string message) => Log("WARN", message, error);
        public void Error(string message) => Log("ERROR", message, null);
        public void Error(Exception error, string message) => Log("ERROR", message, error);
    }

    public static class LogManager
    {
        public static Logger GetCurrentClassLogger() => new();
    }
}

namespace Caliburn.Micro
{
    public interface IHandle<T>
    {
        Task HandleAsync(T message, CancellationToken cancellationToken);
    }

    public interface IEventAggregator
    {
        void Subscribe(object subscriber, Func<Func<Task>, Task> marshal);
        void Unsubscribe(object subscriber);
        Task PublishAsync(object message, Func<Func<Task>, Task> marshal, CancellationToken cancellationToken);
    }

    public static class Execute
    {
        // The probe has no UI thread; upstream's UI-thread marshal becomes a
        // plain background dispatch. Delivery semantics are unchanged.
        public static Task OnUIThreadAsync(Func<Task> func) => Task.Run(func);
    }

    public sealed class EventAggregator : IEventAggregator
    {
        private readonly object _lock = new();
        private readonly List<(object Subscriber, Func<Func<Task>, Task> Marshal)> _subscriptions = new();

        public void Subscribe(object subscriber, Func<Func<Task>, Task> marshal)
        {
            lock (_lock)
            {
                _subscriptions.Add((subscriber, marshal));
            }
        }

        public void Unsubscribe(object subscriber)
        {
            lock (_lock)
            {
                _subscriptions.RemoveAll(entry => ReferenceEquals(entry.Subscriber, subscriber));
            }
        }

        public async Task PublishAsync(object message, Func<Func<Task>, Task> marshal, CancellationToken cancellationToken)
        {
            List<(object Subscriber, Func<Func<Task>, Task> Marshal)> snapshot;
            lock (_lock)
            {
                snapshot = _subscriptions.ToList();
            }

            var tasks = new List<Task>();
            foreach (var (subscriber, subscriberMarshal) in snapshot)
            {
                var handleMethod = FindHandler(subscriber.GetType(), message.GetType());
                if (handleMethod == null)
                    continue;

                var target = subscriber;
                var method = handleMethod;
                tasks.Add(subscriberMarshal(() =>
                {
                    var result = method.Invoke(target, new object[] { message, cancellationToken });
                    return result as Task ?? Task.CompletedTask;
                }));
            }

            await Task.WhenAll(tasks);
        }

        private static MethodInfo FindHandler(Type subscriberType, Type messageType)
        {
            foreach (var iface in subscriberType.GetInterfaces())
            {
                if (iface.IsGenericType
                    && iface.GetGenericTypeDefinition() == typeof(IHandle<>)
                    && iface.GetGenericArguments()[0].IsAssignableFrom(messageType))
                {
                    return iface.GetMethod("HandleAsync");
                }
            }

            return null;
        }
    }

    public static class EventAggregatorExtensions
    {
        public static void SubscribeOnPublishedThread(this IEventAggregator aggregator, object subscriber)
        {
            aggregator.Subscribe(subscriber, f => f());
        }

        public static Task PublishOnBackgroundThreadAsync(this IEventAggregator aggregator, object message, CancellationToken cancellationToken)
        {
            return aggregator.PublishAsync(message, f => Task.Factory.StartNew(f, default, TaskCreationOptions.None, TaskScheduler.Default), cancellationToken);
        }

        public static Task PublishOnCurrentThreadAsync(this IEventAggregator aggregator, object message, CancellationToken cancellationToken)
        {
            return aggregator.PublishAsync(message, f => f(), cancellationToken);
        }

        public static Task PublishOnUIThreadAsync(this IEventAggregator aggregator, object message, CancellationToken cancellationToken)
        {
            return aggregator.PublishAsync(message, f => Execute.OnUIThreadAsync(f), cancellationToken);
        }
    }
}

namespace Ciribob.DCS.SimpleRadio.Standalone.Common.Settings
{
    public enum GlobalSettingsKeys
    {
        IdleTimeOut
    }

    public sealed class ClientSettingValue
    {
        public int IntValue => 600;
    }

    // Only the idle-timeout read used by TCPClientHandler is shimmed; the
    // value matches upstream's default (600 s).
    public sealed class GlobalSettingsStore
    {
        public static GlobalSettingsStore Instance { get; } = new();

        public ClientSettingValue GetClientSetting(GlobalSettingsKeys key) => new();
    }
}

namespace Ciribob.DCS.SimpleRadio.Standalone.Common.Helpers
{
    public static class UpdaterChecker
    {
        // Same expression as upstream; the probe assembly pins the SRS
        // 2.4.1.0 compatibility version (StockClientProbe.csproj).
        public static readonly string VERSION =
            System.Reflection.Assembly.GetEntryAssembly().GetName().Version.ToString();

        // Value copied from upstream Helpers/UpdaterChecker.cs at d01f540c.
        public static readonly string MINIMUM_PROTOCOL_VERSION = "1.9.0.0";
    }
}
